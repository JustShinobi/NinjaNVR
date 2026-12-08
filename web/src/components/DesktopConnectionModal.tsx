import React, { useState } from "react";
import {
  Check,
  Download,
  ExternalLink,
  Maximize2,
  Monitor,
  Pin,
  Plus,
  RefreshCw,
  Server,
  ShieldAlert,
  Trash2,
  X,
} from "lucide-react";
import { useI18n } from "../i18n";
import { useSheetDismiss } from "../utils/useSheetDismiss";
import {
  DesktopServerProfileView,
  DesktopStatusPayload,
  DesktopWindowAction,
  activateDesktopProfile,
  checkDesktopUpdate,
  deleteDesktopProfile,
  formatFingerprintBlocks,
  formatUpdateByteProgress,
  installDesktopUpdate,
  invokeDesktopWindowAction,
  normalizeDesktopServerUrl,
  probeDesktopServer,
  saveDesktopProfile,
} from "../utils/desktopBridge";

export interface DesktopConnectionModalProps {
  status: DesktopStatusPayload;
  open: boolean;
  onboardingRequired: boolean;
  onClose: () => void;
  onStatusChange: (next: DesktopStatusPayload, serverSwitched: boolean) => void;
}

export const DesktopConnectionModal: React.FC<DesktopConnectionModalProps> = ({
  status,
  open,
  onboardingRequired,
  onClose,
  onStatusChange,
}) => {
  const { t } = useI18n();
  const [editingId, setEditingId] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [url, setUrl] = useState("");
  const [apiToken, setApiToken] = useState("");
  const [clearSavedToken, setClearSavedToken] = useState(false);
  const [hasExistingToken, setHasExistingToken] = useState(false);
  const [busy, setBusy] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [updateActionError, setUpdateActionError] = useState<{
    phaseAtError: string;
    message: string;
  } | null>(null);
  const [pendingUntrustedTls, setPendingUntrustedTls] = useState<{
    normalizedUrl: string;
    sha256: string;
    subject: string;
  } | null>(null);

  const isOpen = open || onboardingRequired;
  const modalRef = useSheetDismiss<HTMLDivElement>(isOpen, onClose, {
    dismissible: !onboardingRequired,
  });

  if (!isOpen) {
    return null;
  }

  const resetForm = () => {
    setEditingId(null);
    setName("");
    setUrl("");
    setApiToken("");
    setClearSavedToken(false);
    setHasExistingToken(false);
    setPendingUntrustedTls(null);
    setErrorMsg(null);
  };

  const beginEdit = (prof: DesktopServerProfileView) => {
    setEditingId(prof.id);
    setName(prof.name);
    setUrl(prof.url);
    setApiToken("");
    setClearSavedToken(false);
    setHasExistingToken(prof.has_api_token);
    setPendingUntrustedTls(null);
    setErrorMsg(null);
  };

  const commitSave = async (trustedFingerprint: string | null) => {
    const normalized = normalizeDesktopServerUrl(url);
    if (!normalized) {
      setErrorMsg(`${t.desktop.connectionFailed}: ${url}`);
      return;
    }
    setBusy(true);
    setErrorMsg(null);
    try {
      const prevEdited = editingId
        ? status.profiles.find((p) => p.id === editingId) ?? null
        : null;
      const existingTrusted =
        trustedFingerprint ??
        (prevEdited && prevEdited.url === normalized
          ? prevEdited.trusted_tls_sha256
          : null);
      const candidateToken = apiToken.trim() ? apiToken.trim() : null;
      const probe = await probeDesktopServer(
        normalized,
        existingTrusted,
        candidateToken
      );
      if (!probe.reachable) {
        if (probe.untrusted_tls) {
          setPendingUntrustedTls({
            normalizedUrl: probe.normalized_url || normalized,
            sha256: probe.untrusted_tls.sha256_fingerprint,
            subject: probe.untrusted_tls.subject,
          });
          setBusy(false);
          return;
        }
        setErrorMsg(probe.error || t.desktop.connectionFailed);
        setBusy(false);
        return;
      }

      const prevActive = status.active_profile_id;
      const shouldActivate =
        onboardingRequired || !prevActive || prevActive === editingId || !editingId;
      const nextStatus = await saveDesktopProfile({
        id: editingId,
        name: name.trim() || new URL(normalized).host,
        url: probe.normalized_url || normalized,
        api_token: apiToken.trim() ? apiToken.trim() : null,
        clear_api_token: clearSavedToken,
        trusted_tls_sha256: existingTrusted,
        activate: shouldActivate,
      });
      resetForm();
      onStatusChange(nextStatus, shouldActivate);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : t.desktop.connectionFailed);
    } finally {
      setBusy(false);
    }
  };
  const handleActivate = async (profileId: string) => {
    setBusy(true);
    setErrorMsg(null);
    try {
      const next = await activateDesktopProfile(profileId);
      onStatusChange(next, true);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : t.desktop.connectionFailed);
    } finally {
      setBusy(false);
    }
  };

  const handleDelete = async (profileId: string) => {
    setBusy(true);
    setErrorMsg(null);
    try {
      const wasActive = status.active_profile_id === profileId;
      const next = await deleteDesktopProfile(profileId);
      if (editingId === profileId) {
        resetForm();
      }
      onStatusChange(next, wasActive);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : t.desktop.connectionFailed);
    } finally {
      setBusy(false);
    }
  };

  const handleWindowAction = async (action: DesktopWindowAction) => {
    try {
      const next = await invokeDesktopWindowAction(action);
      onStatusChange(next, false);
    } catch (err) {
      setErrorMsg(err instanceof Error ? err.message : t.desktop.connectionFailed);
    }
  };

  const upd = status.update;
  const updateTransitioning =
    upd.phase === "downloading" ||
    upd.phase === "verifying" ||
    upd.phase === "installing" ||
    upd.phase === "restarting";
  const updateChecking = upd.phase === "checking";

  const handleCheckUpdate = async () => {
    setUpdateActionError(null);
    try {
      const next = await checkDesktopUpdate();
      onStatusChange(next, false);
    } catch (err) {
      setUpdateActionError({
        phaseAtError: upd.phase,
        message: err instanceof Error ? err.message : t.desktop.connectionFailed,
      });
    }
  };

  const handleInstallUpdate = async () => {
    setUpdateActionError(null);
    try {
      const next = await installDesktopUpdate();
      onStatusChange(next, false);
    } catch (err) {
      setUpdateActionError({
        phaseAtError: upd.phase,
        message: err instanceof Error ? err.message : t.desktop.connectionFailed,
      });
    }
  };

  const displayedUpdateError =
    upd.error ??
    (updateActionError && updateActionError.phaseAtError === upd.phase
      ? updateActionError.message
      : null);

  const progressInfo = formatUpdateByteProgress(upd.downloaded_bytes, upd.total_bytes);
  const updatePhaseLabel =
    upd.phase === "downloading"
      ? t.desktop.phaseDownloading
      : upd.phase === "verifying"
      ? t.desktop.phaseVerifying
      : upd.phase === "installing"
      ? t.desktop.phaseInstalling
      : upd.phase === "restarting"
      ? t.desktop.phaseRestarting
      : null;

  return (
    <div
      className={`nvr-desktop-modal-backdrop ${onboardingRequired ? "is-onboarding" : ""}`}
      data-testid="desktop-connection-modal"
      onClick={(ev) => {
        if (!onboardingRequired && ev.target === ev.currentTarget) {
          onClose();
        }
      }}
    >
      <div
        ref={modalRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby="nvr-desktop-modal-title"
        className="nvr-cfg-card"
        style={{
          width: "100%",
          maxWidth: 640,
          maxHeight: "90vh",
          overflowY: "auto",
          padding: 20,
          display: "flex",
          flexDirection: "column",
          gap: 16,
          background: "var(--bg-panel)",
          borderColor: "var(--border-strong)",
          boxShadow: "var(--shadow-card)",
        }}
      >
        <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 12 }}>
          <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
            <Server size={18} style={{ color: "var(--signal-accent-text)" }} aria-hidden="true" />
            <h2
              id="nvr-desktop-modal-title"
              className="mono"
              style={{ margin: 0, fontSize: "var(--text-md)", color: "var(--text-primary)" }}
            >
              {t.desktop.modalTitle}
            </h2>
          </div>
          {!onboardingRequired && (
            <button
              type="button"
              className="nvr-btn sm"
              aria-label={t.desktop.closeBtn}
              onClick={onClose}
            >
              <X size={15} aria-hidden="true" />
            </button>
          )}
        </div>

        <p style={{ margin: 0, fontSize: "var(--text-sm)", color: "var(--text-secondary)", lineHeight: 1.45 }}>
          {t.desktop.onboardingSubtitle}
        </p>

        {errorMsg && (
          <div
            role="alert"
            style={{
              padding: "8px 10px",
              background: "var(--signal-alert-tint)",
              border: "1px solid var(--signal-alert-border)",
              color: "var(--signal-alert-text)",
              borderRadius: 3,
              fontSize: "var(--text-sm)",
            }}
          >
            {errorMsg}
          </div>
        )}
        <section
          className="nvr-subcard"
          style={{
            display: "flex",
            flexDirection: "column",
            gap: 8,
            padding: 12,
          }}
        >
          <div className="mono" style={{ fontSize: "var(--text-xs)", color: "var(--text-secondary)", fontWeight: 700 }}>
            {t.desktop.savedServersTitle}
          </div>
          {status.profiles.length === 0 ? (
            <div style={{ fontSize: "var(--text-sm)", color: "var(--text-muted)" }}>
              {t.desktop.noServersYet}
            </div>
          ) : (
            <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
              {status.profiles.map((prof) => {
                const isActive = status.active_profile_id === prof.id;
                return (
                  <div
                    key={prof.id}
                    style={{
                      display: "flex",
                      alignItems: "center",
                      justifyContent: "space-between",
                      gap: 10,
                      flexWrap: "wrap",
                      padding: "8px 10px",
                      background: "var(--bg-panel)",
                      border: `1px solid ${isActive ? "var(--signal-live-border)" : "var(--border-hairline)"}`,
                      borderRadius: 3,
                    }}
                  >
                    <div style={{ display: "flex", flexDirection: "column", gap: 2, minWidth: 0, flex: "1 1 180px" }}>
                      <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                        <span style={{ fontWeight: 600, color: "var(--text-primary)", fontSize: "var(--text-base)", overflowWrap: "anywhere" }}>
                          {prof.name}
                        </span>
                        {isActive && (
                          <span
                            className="mono"
                            style={{
                              fontSize: "var(--text-xs)",
                              padding: "1px 6px",
                              background: "var(--signal-live-tint)",
                              border: "1px solid var(--signal-live-border)",
                              color: "var(--signal-live-text)",
                              borderRadius: 2,
                            }}
                          >
                            {t.desktop.activeBadge}
                          </span>
                        )}
                      </div>
                      <span className="mono" style={{ fontSize: "var(--text-xs)", color: "var(--text-muted)", overflowWrap: "anywhere" }}>
                        {prof.url}
                      </span>
                    </div>
                    <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
                      {!isActive && (
                        <button
                          type="button"
                          className="nvr-btn sm primary"
                          disabled={busy}
                          onClick={() => void handleActivate(prof.id)}
                        >
                          <Check size={13} aria-hidden="true" />
                          {t.desktop.connectBtn}
                        </button>
                      )}
                      <button
                        type="button"
                        className="nvr-btn sm"
                        disabled={busy}
                        onClick={() => beginEdit(prof)}
                      >
                        {t.desktop.editBtn}
                      </button>
                      <button
                        type="button"
                        className="nvr-btn sm"
                        aria-label={`${t.desktop.deleteBtn} ${prof.name}`}
                        disabled={busy}
                        onClick={() => void handleDelete(prof.id)}
                      >
                        <Trash2 size={13} aria-hidden="true" />
                      </button>
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </section>
        <form
          className="nvr-subcard"
          onSubmit={(ev) => {
            ev.preventDefault();
            setPendingUntrustedTls(null);
            void commitSave(null);
          }}
          style={{
            display: "flex",
            flexDirection: "column",
            gap: 10,
            padding: 12,
          }}
        >
          <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
            <Plus size={14} style={{ color: "var(--signal-accent-text)" }} aria-hidden="true" />
            <span className="mono" style={{ fontSize: "var(--text-xs)", color: "var(--text-secondary)", fontWeight: 700 }}>
              {editingId ? t.desktop.editServerTitle : t.desktop.addServerTitle}
            </span>
          </div>

          <div
            style={{
              display: "grid",
              gridTemplateColumns: "repeat(auto-fit, minmax(min(100%, 210px), 1fr))",
              gap: 10,
            }}
          >
            <label style={{ display: "flex", flexDirection: "column", gap: 4, minWidth: 0, fontSize: "var(--text-xs)", color: "var(--text-secondary)" }}>
              {t.desktop.profileNameLabel}
              <input
                type="text"
                className="nvr-input"
                style={{ width: "100%", minWidth: 0 }}
                value={name}
                placeholder={t.desktop.profileNamePlaceholder}
                onChange={(ev) => setName(ev.target.value)}
              />
            </label>
            <label style={{ display: "flex", flexDirection: "column", gap: 4, minWidth: 0, fontSize: "var(--text-xs)", color: "var(--text-secondary)" }}>
              {t.desktop.serverUrlLabel}
              <input
                type="text"
                required
                className="nvr-input mono"
                style={{ width: "100%", minWidth: 0 }}
                value={url}
                placeholder={t.desktop.serverUrlPlaceholder}
                onChange={(ev) => {
                  setUrl(ev.target.value);
                  setPendingUntrustedTls(null);
                }}
              />
            </label>
          </div>

          <label style={{ display: "flex", flexDirection: "column", gap: 4, minWidth: 0, fontSize: "var(--text-xs)", color: "var(--text-secondary)" }}>
            {t.desktop.apiTokenLabel}
            <input
              type="password"
              autoComplete="off"
              className="nvr-input mono"
              style={{ width: "100%", minWidth: 0 }}
              value={apiToken}
              placeholder={
                hasExistingToken && !clearSavedToken
                  ? t.desktop.apiTokenKeepHint
                  : t.desktop.apiTokenPlaceholder
              }
              onChange={(ev) => {
                setApiToken(ev.target.value);
                if (ev.target.value.trim()) setClearSavedToken(false);
              }}
            />
          </label>

          {hasExistingToken && !clearSavedToken && (
            <div>
              <button
                type="button"
                className="nvr-btn sm"
                onClick={() => setClearSavedToken(true)}
              >
                {t.desktop.clearTokenBtn}
              </button>
            </div>
          )}

          {pendingUntrustedTls && (
            <div
              role="alert"
              style={{
                display: "flex",
                flexDirection: "column",
                gap: 8,
                padding: 10,
                background: "var(--signal-motion-tint)",
                border: "1px solid var(--signal-motion-border)",
                borderRadius: 3,
              }}
            >
              <div style={{ display: "flex", alignItems: "center", gap: 6, color: "var(--signal-motion-text)", fontWeight: 700, fontSize: "var(--text-sm)" }}>
                <ShieldAlert size={15} aria-hidden="true" />
                {t.desktop.tlsWarningTitle}
              </div>
              <div style={{ fontSize: "var(--text-xs)", color: "var(--text-primary)", lineHeight: 1.4 }}>
                {t.desktop.tlsWarningBody}
              </div>
              {pendingUntrustedTls.subject && (
                <div className="mono" style={{ fontSize: "var(--text-xs)", color: "var(--text-secondary)" }}>
                  {t.desktop.tlsSubjectLabel}: {pendingUntrustedTls.subject}
                </div>
              )}
              <div
                className="mono"
                style={{
                  fontSize: "var(--text-xs)",
                  padding: "6px 8px",
                  background: "var(--bg-input)",
                  border: "1px solid var(--border-input)",
                  color: "var(--text-primary)",
                  wordBreak: "break-all",
                  borderRadius: 2,
                }}
              >
                {t.desktop.tlsFingerprintLabel}: {formatFingerprintBlocks(pendingUntrustedTls.sha256)}
              </div>
              <div style={{ display: "flex", justifyContent: "flex-end" }}>
                <button
                  type="button"
                  className="nvr-btn primary"
                  disabled={busy}
                  onClick={() => void commitSave(pendingUntrustedTls.sha256)}
                >
                  {t.desktop.trustCertAndConnectBtn}
                </button>
              </div>
            </div>
          )}

          <div style={{ display: "flex", justifyContent: "flex-end", gap: 8 }}>
            {editingId && (
              <button type="button" className="nvr-btn" disabled={busy} onClick={resetForm}>
                {t.desktop.cancelEditBtn}
              </button>
            )}
            <button type="submit" className="nvr-btn primary" disabled={busy || !url.trim()}>
              {busy ? t.desktop.probingBtn : t.desktop.probeAndSaveBtn}
            </button>
          </div>
        </form>
        <section
          className="nvr-subcard"
          style={{
            display: "flex",
            flexDirection: "column",
            gap: 10,
            padding: 12,
          }}
        >
          <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
            <Monitor size={14} style={{ color: "var(--signal-accent-text)" }} aria-hidden="true" />
            <span className="mono" style={{ fontSize: "var(--text-xs)", color: "var(--text-secondary)", fontWeight: 700 }}>
              {t.desktop.videoWallTitle}
            </span>
          </div>

          <div style={{ display: "flex", flexWrap: "wrap", gap: 8 }}>
            <button
              type="button"
              className="nvr-btn sm"
              disabled={!status.active_profile_id}
              onClick={() => void handleWindowAction({ action: "spawn_wall_window" })}
            >
              <ExternalLink size={13} aria-hidden="true" />
              {t.desktop.newWallWindowBtn}
            </button>
            <button
              type="button"
              aria-pressed={status.fullscreen}
              className={`nvr-btn sm ${status.fullscreen ? "active" : ""}`}
              onClick={() => void handleWindowAction({ action: "toggle_fullscreen" })}
            >
              <Maximize2 size={13} aria-hidden="true" />
              {t.desktop.fullscreenBtn}
            </button>
            <button
              type="button"
              aria-pressed={status.always_on_top}
              className={`nvr-btn sm ${status.always_on_top ? "active" : ""}`}
              onClick={() =>
                void handleWindowAction({
                  action: "set_always_on_top",
                  enabled: !status.always_on_top,
                })
              }
            >
              <Pin size={13} aria-hidden="true" />
              {t.desktop.alwaysOnTopLabel}
            </button>
          </div>

          <div style={{ display: "flex", flexWrap: "wrap", gap: 16, fontSize: "var(--text-xs)", color: "var(--text-secondary)" }}>
            <label className="nvr-cleanup-check nvr-desktop-check-label">
              <input
                type="checkbox"
                checked={status.prevent_display_sleep}
                onChange={(ev) =>
                  void handleWindowAction({
                    action: "set_prevent_display_sleep",
                    enabled: ev.target.checked,
                  })
                }
              />
              {t.desktop.preventSleepLabel}
            </label>
            <label className="nvr-cleanup-check nvr-desktop-check-label">
              <input
                type="checkbox"
                checked={status.minimize_to_tray}
                onChange={(ev) =>
                  void handleWindowAction({
                    action: "set_minimize_to_tray",
                    enabled: ev.target.checked,
                  })
                }
              />
              {t.desktop.minimizeToTrayLabel}
            </label>
          </div>
        </section>

        <section
          className="nvr-subcard"
          data-testid="desktop-self-update-section"
          style={{
            display: "flex",
            flexDirection: "column",
            gap: 10,
            padding: 12,
          }}
        >
          <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8, flexWrap: "wrap" }}>
            <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
              <Download size={14} style={{ color: "var(--signal-accent-text)" }} aria-hidden="true" />
              <span className="mono" style={{ fontSize: "var(--text-xs)", color: "var(--text-secondary)", fontWeight: 700 }}>
                {t.desktop.updateTitle}
              </span>
            </div>
            <div className="mono" style={{ display: "inline-flex", alignItems: "center", gap: 6, fontSize: "var(--text-xs)", color: "var(--text-muted)" }}>
              <span>
                {t.desktop.currentVersionLabel}: v{upd.current_version}
              </span>
              <span
                style={{
                  padding: "1px 6px",
                  background: "var(--bg-panel)",
                  border: "1px solid var(--border-hairline)",
                  color: "var(--text-secondary)",
                  borderRadius: 2,
                }}
              >
                {upd.install_mode === "nsis_installer"
                  ? t.desktop.installModeNsis
                  : t.desktop.installModePortable}
              </span>
            </div>
          </div>

          <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 10, flexWrap: "wrap" }}>
            <label className="nvr-cleanup-check nvr-desktop-check-label" style={{ fontSize: "var(--text-xs)", color: "var(--text-secondary)" }}>
              <input
                type="checkbox"
                disabled={updateChecking || updateTransitioning}
                checked={upd.include_prereleases}
                onChange={(ev) =>
                  void handleWindowAction({
                    action: "set_update_include_prereleases",
                    enabled: ev.target.checked,
                  })
                }
              />
              {t.desktop.includePrereleasesLabel}
            </label>

            <button
              type="button"
              className="nvr-btn sm"
              data-testid="desktop-check-updates-btn"
              disabled={updateChecking || updateTransitioning}
              onClick={() => void handleCheckUpdate()}
            >
              <RefreshCw size={13} aria-hidden="true" />
              {updateChecking ? t.desktop.checkingUpdatesBtn : t.desktop.checkUpdatesBtn}
            </button>
          </div>

          {upd.phase === "up_to_date" && !upd.available && (
            <div className="mono" style={{ fontSize: "var(--text-xs)", color: "var(--signal-live-text)" }}>
              {t.desktop.upToDateStatus} (v{upd.current_version})
            </div>
          )}

          {upd.available && (
            <div
              style={{
                display: "flex",
                flexDirection: "column",
                gap: 8,
                padding: 10,
                background: "var(--signal-accent-tint)",
                border: "1px solid var(--signal-accent-border)",
                borderRadius: 3,
              }}
            >
              <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 10, flexWrap: "wrap" }}>
                <div style={{ display: "flex", flexDirection: "column", gap: 2 }}>
                  <span className="mono" style={{ fontSize: "var(--text-sm)", fontWeight: 700, color: "var(--text-primary)" }}>
                    {t.desktop.updateAvailableLabel}: v{upd.available.version}
                  </span>
                  <span className="mono" style={{ fontSize: "var(--text-xs)", color: "var(--text-secondary)", overflowWrap: "anywhere" }}>
                    {upd.available.asset_name} ({(upd.available.asset_size_bytes / (1024 * 1024)).toFixed(1)} MB)
                  </span>
                </div>

                {!updateTransitioning && (
                  <button
                    type="button"
                    className="nvr-btn sm primary"
                    data-testid="desktop-install-update-btn"
                    disabled={updateChecking}
                    onClick={() => void handleInstallUpdate()}
                  >
                    <Download size={13} aria-hidden="true" />
                    {t.desktop.installAndReopenBtn}
                  </button>
                )}
              </div>

              {upd.available.release_notes_excerpt && !updateTransitioning && (
                <pre
                  className="mono"
                  style={{
                    margin: 0,
                    maxHeight: 110,
                    overflowY: "auto",
                    whiteSpace: "pre-wrap",
                    padding: "6px 8px",
                    fontSize: "var(--text-xs)",
                    background: "var(--bg-panel)",
                    border: "1px solid var(--border-hairline)",
                    color: "var(--text-secondary)",
                    borderRadius: 2,
                  }}
                >
                  {upd.available.release_notes_excerpt}
                </pre>
              )}
            </div>
          )}

          {updateTransitioning && (
            <div style={{ display: "flex", flexDirection: "column", gap: 6 }} role="status" aria-live="polite">
              <div className="nvr-cleanup-progress-head mono" style={{ fontSize: "var(--text-xs)" }}>
                <span className="nvr-cleanup-progress-phase">{updatePhaseLabel}</span>
                {upd.phase === "downloading" && <span>{progressInfo.label}</span>}
              </div>
              <div
                className={`nvr-cleanup-progress-track ${
                  upd.phase !== "downloading" || progressInfo.ratio === null ? "is-indeterminate" : ""
                }`}
              >
                <div
                  className="nvr-cleanup-progress-fill"
                  style={
                    upd.phase === "downloading" && progressInfo.ratio !== null
                      ? { transform: `scaleX(${progressInfo.ratio.toFixed(4)})` }
                      : undefined
                  }
                />
              </div>
            </div>
          )}

          {displayedUpdateError && (
            <div
              role="alert"
              style={{
                padding: "8px 10px",
                background: "var(--signal-alert-tint)",
                border: "1px solid var(--signal-alert-border)",
                color: "var(--signal-alert-text)",
                borderRadius: 3,
                fontSize: "var(--text-xs)",
              }}
            >
              {displayedUpdateError}
            </div>
          )}
        </section>
      </div>
    </div>
  );
};
