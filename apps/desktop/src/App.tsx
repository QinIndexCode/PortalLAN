import { useCallback, useEffect, useRef, useState } from "react";
import { emit, listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { AlertTriangle, QrCode, Settings, Sun, Moon, Link2, X, Minus, MonitorSmartphone, Smartphone, Gamepad2, CircleStop } from "lucide-react";
import { api } from "./lib/api";
import { useI18n } from "./i18n";
import type {
  AuditLogView,
  LocalNodeStatus,
  McpConfirmPayload,
  PairedDeviceView,
  QrTicketView,
  SasConfirmPayload,
  SpeedLimitChangedPayload,
  TransferRowView,
  UpdateInfo,
} from "./types";
import { PortalMark } from "./components/PortalMark";
import { QrBox } from "./components/QrBox";
import { DeviceCard } from "./components/DeviceCard";
import { TransferRow } from "./components/TransferRow";
import { McpConfirmModal } from "./components/McpConfirmModal";
import { SasConfirmModal } from "./components/SasConfirmModal";
import { SettingsDrawer } from "./components/SettingsDrawer";
import { GetAndroidModal } from "./components/GetAndroidModal";
import { UpdateModal } from "./components/UpdateModal";

function normVer(v: string | null | undefined): string {
  return (v ?? "").trim().replace(/^[vV]/, "");
}

const THEME_STORAGE_KEY = "portallan.theme";

function loadInitialTheme(): "light" | "dark" {
  try {
    const saved = window.localStorage.getItem(THEME_STORAGE_KEY);
    if (saved === "light" || saved === "dark") return saved;
  } catch {
    // ignore storage errors
  }
  return window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

export default function App() {
  const { t } = useI18n();
  const [theme, setTheme] = useState<"light" | "dark">(loadInitialTheme);
  const [status, setStatus] = useState<LocalNodeStatus | null>(null);
  const [devices, setDevices] = useState<PairedDeviceView[]>([]);
  const [transfers, setTransfers] = useState<TransferRowView[]>([]);
  const [audits, setAudits] = useState<AuditLogView[]>([]);
  const [showSettings, setShowSettings] = useState(false);

  const [qrTicket, setQrTicket] = useState<QrTicketView | null>(null);
  const [pairRemaining, setPairRemaining] = useState(0);
  const [manualAddr, setManualAddr] = useState("");
  const [manualConnecting, setManualConnecting] = useState(false);
  const [showManual, setShowManual] = useState(false);
  const [dragHoverId, setDragHoverId] = useState<string | null>(null);
  const [toast, setToast] = useState<{ text: string; isError: boolean } | null>(null);
  const toastTimerRef = useRef<number | null>(null);
  const refreshInFlightRef = useRef(false);
  const refreshQueuedRef = useRef(false);
  const [mcpQueue, setMcpQueue] = useState<Array<{ payload: McpConfirmPayload; receivedAtMs: number }>>([]);
  const [sasQueue, setSasQueue] = useState<Array<{ payload: SasConfirmPayload; receivedAtMs: number }>>([]);
  const [quitConfirmOpen, setQuitConfirmOpen] = useState(false);
  const [showGetAndroid, setShowGetAndroid] = useState(false);
  const [availableUpdate, setAvailableUpdate] = useState<UpdateInfo | null>(null);
  const [dismissedMismatchIds, setDismissedMismatchIds] = useState<Record<string, string>>({});

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
    api.applyWindowTheme(theme)
      .then((rounded) => {
        if (rounded) {
          document.documentElement.setAttribute("data-native-round", "true");
        } else {
          document.documentElement.removeAttribute("data-native-round");
        }
      })
      .catch(() => {});
  }, [theme]);

  useEffect(() => {
    let cancelled = false;
    let cleanupTheme: (() => void) | undefined;
    const onStorage = (e: StorageEvent) => {
      if (e.key === THEME_STORAGE_KEY && (e.newValue === "light" || e.newValue === "dark")) {
        setTheme(e.newValue);
      }
    };
    window.addEventListener("storage", onStorage);
    listen<string>("theme-changed", (ev) => {
      if (ev.payload === "light" || ev.payload === "dark") {
        setTheme(ev.payload);
      }
    })
      .then((fn) => {
        if (cancelled) fn();
        else cleanupTheme = fn;
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      window.removeEventListener("storage", onStorage);
      if (cleanupTheme) cleanupTheme();
    };
  }, []);

  const toggleTheme = () => {
    const next = theme === "dark" ? "light" : "dark";
    setTheme(next);
    try {
      window.localStorage.setItem(THEME_STORAGE_KEY, next);
    } catch {
      // ignore storage errors
    }
    emit("theme-changed", next).catch(() => {});
  };

  const showNotice = useCallback((text: string, isError = false) => {
    if (toastTimerRef.current !== null) {
      window.clearTimeout(toastTimerRef.current);
    }
    setToast({ text, isError });
    toastTimerRef.current = window.setTimeout(
      () => {
        setToast((cur) => (cur?.text === text ? null : cur));
        toastTimerRef.current = null;
      },
      isError ? 5000 : 2600
    );
  }, []);

  useEffect(() => {
    return () => {
      if (toastTimerRef.current !== null) {
        window.clearTimeout(toastTimerRef.current);
      }
    };
  }, []);

  const refresh = useCallback(async () => {
    if (refreshInFlightRef.current) {
      refreshQueuedRef.current = true;
      return;
    }
    refreshInFlightRef.current = true;
    try {
      do {
        refreshQueuedRef.current = false;
        const [st, devs, txs, logs] = await Promise.all([
          api.getStatus(),
          api.listDevices(),
          api.listTransfers(),
          api.listAuditLogs(),
        ]);
        setStatus(st);
        setDevices(devs);
        setTransfers(txs);
        setAudits(logs);
      } while (refreshQueuedRef.current);
    } catch {
      // ignore during startup/shutdown race
    } finally {
      refreshInFlightRef.current = false;
    }
  }, []);

  const refreshRef = useRef(refresh);
  const showNoticeRef = useRef(showNotice);
  const tRef = useRef(t);
  refreshRef.current = refresh;
  showNoticeRef.current = showNotice;
  tRef.current = t;

  useEffect(() => {
    let cancelled = false;
    const cleanups: Array<() => void> = [];
    const track = (p: Promise<() => void>) => {
      p.then((fn) => {
        if (cancelled) fn();
        else cleanups.push(fn);
      }).catch(() => {});
    };

    refresh();
    api.getAvailableUpdate().then((u) => {
      if (!cancelled && u) setAvailableUpdate(u);
    }).catch(() => {});
    const poll = window.setInterval(() => {
      if (!document.hidden && !refreshInFlightRef.current) {
        refresh();
      }
    }, 1200);
    const onVisibility = () => {
      if (!document.hidden) {
        refresh();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    track(
      listen<McpConfirmPayload>("mcp-confirm-request", (e) => {
        const nowMs = Date.now();
        setMcpQueue((prev) =>
          prev.some((x) => x.payload.request_id === e.payload.request_id)
            ? prev
            : [...prev, { payload: e.payload, receivedAtMs: nowMs }]
        );
      })
    );
    track(
      listen<SasConfirmPayload>("sas-confirm-request", (e) => {
        const nowMs = Date.now();
        setSasQueue((prev) =>
          prev.some((x) => x.payload.request_id === e.payload.request_id)
            ? prev
            : [...prev, { payload: e.payload, receivedAtMs: nowMs }]
        );
      })
    );
    track(
      listen("quit-confirm-request", () => {
        setQuitConfirmOpen(true);
      })
    );
    track(
      listen("state-updated", () => {
        refresh();
      })
    );
    track(
      listen<UpdateInfo>("update-available", (e) => {
        if (e.payload) setAvailableUpdate(e.payload);
      })
    );
    track(
      listen<SpeedLimitChangedPayload>("speed-limit-changed", (e) => {
        const { peer_alias, effective_bps, source } = e.payload;
        if (source === "peer" && effective_bps && effective_bps > 0) {
          const mb = Math.max(1, Math.round(effective_bps / 1_000_000));
          showNoticeRef.current(
            tRef.current("app.noticePeerSpeedLimit", {
              alias: peer_alias,
              rate: `${mb} MB/s`,
            })
          );
        }
        refresh();
      })
    );
    track(
      listen<{ transfers?: TransferRowView[] }>("toast-state", (e) => {
        const updated = e.payload?.transfers;
        if (!updated || updated.length === 0) return;
        setTransfers((prev) => {
          const next = [...prev];
          const fresh: TransferRowView[] = [];
          for (const item of updated) {
            const idx = next.findIndex((r) => r.id === item.id);
            if (idx >= 0) {
              next[idx] = item;
            } else {
              fresh.push(item);
            }
          }
          return fresh.length > 0 ? [...fresh, ...next] : next;
        });
      })
    );
    return () => {
      cancelled = true;
      window.clearInterval(poll);
      document.removeEventListener("visibilitychange", onVisibility);
      for (const fn of cleanups) fn();
    };
  }, [refresh]);

  useEffect(() => {
    let cancelled = false;
    let cleanup: (() => void) | undefined;
    try {
      getCurrentWebview()
        .onDragDropEvent(async (event) => {
          const payload = event.payload;
          const dpr = window.devicePixelRatio || 1;
          if (payload.type === "enter" || payload.type === "over") {
            const el = document.elementFromPoint(payload.position.x / dpr, payload.position.y / dpr);
            const card = el?.closest("[data-device-id]") as HTMLElement | null;
            setDragHoverId(card?.dataset.deviceId ?? null);
          } else if (payload.type === "leave") {
            setDragHoverId(null);
          } else if (payload.type === "drop") {
            const el = document.elementFromPoint(payload.position.x / dpr, payload.position.y / dpr);
            const card = el?.closest("[data-device-id]") as HTMLElement | null;
            const targetId = card?.dataset.deviceId;
            setDragHoverId(null);
            if (payload.paths.length === 0) return;
            if (!targetId) {
              showNoticeRef.current(tRef.current("app.noticeDropOutside"), true);
              return;
            }
            try {
              const res = await api.sendFilesToDevice(targetId, payload.paths, "default");
              if (res.skipped_count > 0) {
                showNoticeRef.current(
                  tRef.current("app.noticeSkippedFiles", {
                    sent: res.file_count,
                    skipped: res.skipped_count,
                    sample: res.skipped_sample ?? "",
                  })
                );
              } else {
                showNoticeRef.current(tRef.current("app.noticeSendingFiles", { count: res.file_count }));
              }
              refreshRef.current();
            } catch (err) {
              showNoticeRef.current(tRef.current("app.noticeSendFailed", { err: String(err) }), true);
            }
          }
        })
        .then((fn) => {
          if (cancelled) fn();
          else cleanup = fn;
        })
        .catch(() => {});
    } catch {
      // outside Tauri webview
    }
    return () => {
      cancelled = true;
      if (cleanup) cleanup();
    };
  }, []);

  useEffect(() => {
    if (!qrTicket) {
      setPairRemaining(0);
      return;
    }
    const tick = () => {
      const rem = Math.max(0, qrTicket.expires_at_unix - Math.floor(Date.now() / 1000));
      setPairRemaining(rem);
      if (rem === 0) setQrTicket(null);
    };
    tick();
    const id = window.setInterval(tick, 500);
    return () => window.clearInterval(id);
  }, [qrTicket]);

  const togglePairQr = async () => {
    try {
      if (qrTicket) {
        await api.closePairing();
        setQrTicket(null);
        return;
      }
      const ticket = await api.openPairingQr();
      setQrTicket(ticket);
    } catch (e) {
      showNotice(t("app.noticeOpenPairFailed", { err: String(e) }), true);
    }
  };

  const submitManualConnect = async () => {
    const raw = manualAddr.trim();
    if (!raw || manualConnecting) return;
    setManualConnecting(true);
    try {
      const res = await api.connectManual(raw, true);
      showNotice(res);
      setShowManual(false);
      setManualAddr("");
      refresh();
    } catch (e) {
      showNotice(t("app.noticeConnectFailed", { err: String(e) }), true);
    } finally {
      setManualConnecting(false);
    }
  };

  const handleMcpRespond = useCallback(async (requestId: string, allow: boolean) => {
    setMcpQueue((prev) => prev.filter((item) => item.payload.request_id !== requestId));
    try {
      await api.respondMcpConfirm(requestId, allow);
    } catch {
      // ignore if request already expired on backend
    }
  }, []);

  const handleSasRespond = useCallback(async (requestId: string, allow: boolean) => {
    setSasQueue((prev) => prev.filter((item) => item.payload.request_id !== requestId));
    try {
      await api.respondSasConfirm(requestId, allow);
    } catch {
      // ignore if request already expired on backend
    }
  }, []);

  const activeMcpConfirm = mcpQueue[0] ?? null;
  const activeSasConfirm = sasQueue[0] ?? null;

  const protoMismatchPeer = status
    ? devices.find(
        (d) =>
          d.online &&
          d.peer_proto_version !== null &&
          d.peer_proto_version !== undefined &&
          d.peer_proto_version !== status.proto_version
      ) ?? null
    : null;
  const appMismatchPeer =
    status && !protoMismatchPeer
      ? devices.find((d) => {
          if (!d.online || !d.peer_app_version) return false;
          const pv = normVer(d.peer_app_version);
          const lv = normVer(status.app_version);
          return pv !== "" && pv !== lv && dismissedMismatchIds[d.device_id] !== pv;
        }) ?? null
      : null;

  const showUpdateModal =
    availableUpdate !== null &&
    !quitConfirmOpen &&
    !activeSasConfirm &&
    !activeMcpConfirm &&
    !showGetAndroid &&
    !qrTicket &&
    !showSettings;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (quitConfirmOpen) {
        e.preventDefault();
        e.stopPropagation?.();
        setQuitConfirmOpen(false);
        return;
      }
      if (showGetAndroid) {
        return;
      }
      if (activeSasConfirm) {
        e.preventDefault();
        e.stopPropagation?.();
        handleSasRespond(activeSasConfirm.payload.request_id, false);
        return;
      }
      if (activeMcpConfirm) {
        e.preventDefault();
        e.stopPropagation?.();
        handleMcpRespond(activeMcpConfirm.payload.request_id, false);
        return;
      }
      if (showUpdateModal) {
        e.preventDefault();
        e.stopPropagation?.();
        setAvailableUpdate(null);
        api.snoozeUpdate().catch(() => {});
        return;
      }
      if (showSettings && status !== null) {
        e.preventDefault();
        e.stopPropagation?.();
        setShowSettings(false);
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [quitConfirmOpen, showGetAndroid, showUpdateModal, activeSasConfirm, activeMcpConfirm, showSettings, status, handleSasRespond, handleMcpRespond]);

  const handleCheckUpdatesAndPrompt = useCallback(async () => {
    try {
      const info = await api.checkForUpdates(true);
      if (info) {
        setShowSettings(false);
        setAvailableUpdate(info);
      } else if (status) {
        showNotice(t("settings.upToDate", { ver: status.app_version }));
      }
    } catch (e) {
      showNotice(t("settings.updateCheckFailed", { err: String(e) }), true);
    }
  }, [status, showNotice, t]);

  const modals = (
    <>
      {activeMcpConfirm && (
        <McpConfirmModal
          key={activeMcpConfirm.payload.request_id}
          request={activeMcpConfirm.payload}
          receivedAtMs={activeMcpConfirm.receivedAtMs}
          onRespond={(allow) => handleMcpRespond(activeMcpConfirm.payload.request_id, allow)}
        />
      )}

      {activeSasConfirm && (
        <SasConfirmModal
          key={activeSasConfirm.payload.request_id}
          request={activeSasConfirm.payload}
          receivedAtMs={activeSasConfirm.receivedAtMs}
          onRespond={(allow) => handleSasRespond(activeSasConfirm.payload.request_id, allow)}
        />
      )}

      {showGetAndroid && (
        <GetAndroidModal onClose={() => setShowGetAndroid(false)} />
      )}

      {showUpdateModal && availableUpdate && (
        <UpdateModal
          update={availableUpdate}
          currentVersion={status?.app_version ?? "1.2.0"}
          onUpdateNow={() => {
            api.openReleaseUrl(availableUpdate.html_url).catch((e) =>
              showNotice(t("app.noticeActionFailed", { err: String(e) }), true)
            );
          }}
          onSnooze={() => {
            setAvailableUpdate(null);
            api.snoozeUpdate().catch(() => {});
          }}
          onIgnore={() => {
            const ver = availableUpdate.version;
            setAvailableUpdate(null);
            api.ignoreUpdateVersion(ver).then(refresh).catch(() => {});
          }}
          onShareAndroid={() => {
            setAvailableUpdate(null);
            setShowGetAndroid(true);
          }}
        />
      )}

      {quitConfirmOpen && (
        <div
          role="dialog"
          aria-modal="true"
          aria-label={t("quit.title")}
          className="pl-backdrop-enter fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4"
        >
          <div className="pl-modal-enter w-full max-w-[340px] rounded-[12px] border border-[var(--border-strong)] bg-[var(--bg-surface)] p-4">
            <div className="text-[13px] font-semibold text-[var(--ink-primary)]">
              {t("quit.title")}
            </div>
            <p className="mt-1.5 text-[12px] text-[var(--ink-secondary)]">{t("quit.body")}</p>
            <div className="mt-3.5 flex justify-end gap-2">
              <button
                autoFocus
                onClick={() => setQuitConfirmOpen(false)}
                className="pl-press rounded-[8px] border border-[var(--border)] bg-[var(--bg-surface)] px-3 py-1.5 text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
              >
                {t("quit.cancel")}
              </button>
              <button
                onClick={() => api.quitApp().catch(() => {})}
                className="pl-press rounded-[8px] px-3 py-1.5 text-[12px] font-medium"
                style={{ background: "var(--led-error)", color: "#fff" }}
              >
                {t("quit.confirm")}
              </button>
            </div>
          </div>
        </div>
      )}
    </>
  );

  if (showSettings && status) {
    return (
      <div className="pl-win-shell h-full bg-[var(--bg-canvas)]">
        <SettingsDrawer
          status={status}
          audits={audits}
          onClose={() => setShowSettings(false)}
          onRefresh={refresh}
          onOpenGetAndroid={() => setShowGetAndroid(true)}
          onUpdateFound={(info) => {
            setShowSettings(false);
            setAvailableUpdate(info);
          }}
        />
        {modals}
      </div>
    );
  }

  return (
    <div className="pl-win-shell pl-view-enter flex h-full flex-col bg-[var(--bg-canvas)]">
      <header
        data-tauri-drag-region
        className="flex items-center justify-between border-b border-[var(--border)] bg-[var(--bg-surface)] px-4 py-3"
      >
        <div data-tauri-drag-region className="flex items-center gap-3">
          <PortalMark size={32} />
          <div data-tauri-drag-region>
            <div data-tauri-drag-region className="flex items-center gap-1.5">
              <span
                data-tauri-drag-region
                className="text-[15px] font-semibold tracking-[-0.02em] text-[var(--ink-primary)]"
              >
                PortalLAN
              </span>
              {status?.mcp_running && (
                <span
                  className="mono rounded-[4px] px-1 text-[9.5px] font-semibold leading-4"
                  style={{
                    color: "var(--led-mcp)",
                    background: "var(--led-mcp-soft)",
                  }}
                >
                  MCP
                </span>
              )}
            </div>
            <div
              data-tauri-drag-region
              className="mono mt-0.5 flex items-center gap-1.5 text-[10.5px] text-[var(--ink-tertiary)]"
            >
              <span
                className="led"
                style={{ background: status ? "var(--led-online)" : "var(--led-offline)" }}
              />
              <span data-tauri-drag-region>
                {status ? `${status.short_fingerprint} · :${status.listen_port}` : t("app.initializing")}
              </span>
            </div>
          </div>
        </div>

        <div className="flex items-center gap-1">
          <button
            title={t("common.toggleTheme")}
            aria-label={t("common.toggleTheme")}
            onClick={toggleTheme}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] border border-[var(--border)] bg-[var(--bg-canvas)] text-[var(--ink-secondary)] transition-colors hover:border-[var(--border-strong)] hover:text-[var(--ink-primary)]"
          >
            {theme === "dark" ? <Sun size={14} strokeWidth={1.6} /> : <Moon size={14} strokeWidth={1.6} />}
          </button>
          <button
            title={t("common.settings")}
            aria-label={t("common.settings")}
            onClick={() => {
              if (!status) {
                showNotice(t("app.noticeNodeNotReady"), true);
                refresh();
                return;
              }
              setShowSettings(true);
            }}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] border border-[var(--border)] bg-[var(--bg-canvas)] text-[var(--ink-secondary)] transition-colors hover:border-[var(--border-strong)] hover:text-[var(--ink-primary)]"
          >
            <Settings size={14} strokeWidth={1.6} />
          </button>
          <span className="mx-1 h-4 w-px bg-[var(--border)]" />
          <button
            title={t("common.minimize")}
            onClick={() => getCurrentWindow().minimize().catch(() => {})}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] text-[var(--ink-tertiary)] transition-colors hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
          >
            <Minus size={14} strokeWidth={1.6} />
          </button>
          <button
            title={t("common.hideToTray")}
            onClick={() => api.hideWindow().catch(() => {})}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] text-[var(--ink-tertiary)] transition-colors hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
          >
            <X size={14} strokeWidth={1.6} />
          </button>
        </div>
      </header>

      <main className="scroll-area flex-1 space-y-3.5 p-4">
        {devices.some((d) => d.online && d.remote_session_active) && (
          <div
            role="alert"
            className="flex items-center justify-between gap-2 rounded-[10px] border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-2"
          >
            <div className="flex min-w-0 items-center gap-2">
              <Gamepad2 size={14} strokeWidth={1.7} style={{ color: "var(--led-error)" }} />
              <span className="truncate text-[12px] font-medium text-[var(--ink-primary)]">
                {t("remote.activeBanner", {
                  alias: devices
                    .filter((d) => d.online && d.remote_session_active)
                    .map((d) => d.alias)
                    .join(", "),
                })}
              </span>
            </div>
            <button
              onClick={async () => {
                try {
                  await api.emergencyStopRemoteControl();
                  showNotice(t("remote.stopped"));
                  refresh();
                } catch (e) {
                  showNotice(t("app.noticeActionFailed", { err: String(e) }), true);
                }
              }}
              className="pl-press flex shrink-0 items-center gap-1.5 rounded-[7px] border border-[var(--border-strong)] bg-[var(--bg-canvas)] px-2.5 py-1 text-[11.5px] font-medium text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
            >
              <CircleStop size={12} strokeWidth={1.7} style={{ color: "var(--led-error)" }} />
              {t("remote.disconnectNow")}
            </button>
          </div>
        )}
        <div className="flex gap-2">
          <button
            onClick={togglePairQr}
            className="pl-press flex h-10 flex-[1.2] items-center justify-center gap-2 rounded-[8px] text-[12.5px] font-medium hover:opacity-90"
            style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
          >
            <QrCode size={15} strokeWidth={1.7} />
            {qrTicket
              ? t("app.closePair", { secs: String(pairRemaining).padStart(2, "0") })
              : t("app.pairQr")}
          </button>
          <button
            onClick={() => setShowManual((v) => !v)}
            className="pl-press flex h-10 flex-1 items-center justify-center gap-1.5 rounded-[8px] border border-[var(--border-strong)] bg-[var(--bg-surface)] text-[12.5px] font-medium text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
          >
            <Link2 size={15} strokeWidth={1.6} />
            {t("app.directIp")}
          </button>
        </div>

        {qrTicket && (
          <div className="pl-panel-enter overflow-hidden rounded-[12px] border border-[var(--border-strong)] bg-[var(--bg-surface)]">
            <div className="flex items-center gap-3.5 p-3.5">
              <QrBox value={qrTicket.uri} size={108} />
              <div className="min-w-0 flex-1">
                <div className="flex items-center justify-between">
                  <span className="text-[13px] font-semibold text-[var(--ink-primary)]">
                    {t("app.pairWindowTitle")}
                  </span>
                  <span className="mono rounded-[6px] bg-[var(--accent-soft)] px-1.5 py-0.5 text-[11px] font-medium text-[var(--ink-primary)]">
                    00:{String(pairRemaining).padStart(2, "0")}
                  </span>
                </div>
                <p className="mt-1 text-[11.5px] leading-relaxed text-[var(--ink-secondary)]">
                  {t("app.pairWindowHint")}
                </p>
                <div className="mono mt-2 space-y-0.5 text-[10.5px] text-[var(--ink-tertiary)]">
                  {qrTicket.candidate_ips.slice(0, 3).map((ip) => (
                    <div key={ip}>
                      {ip}:{qrTicket.port}
                    </div>
                  ))}
                </div>
                <button
                  onClick={() => {
                    api.closePairing().catch(() => {});
                    setQrTicket(null);
                    setShowGetAndroid(true);
                  }}
                  className="pl-press mt-2 inline-flex items-center gap-1 text-[11px] font-medium text-[var(--ink-secondary)] hover:text-[var(--ink-primary)]"
                >
                  <Smartphone size={11.5} strokeWidth={1.7} />
                  {t("app.getAndroidLink")}
                </button>
              </div>
            </div>
            <div className="h-[2px] w-full bg-[var(--bg-tint)]">
              <div
                className="h-full transition-[width] duration-500 linear"
                style={{
                  width: `${(pairRemaining / Math.max(1, qrTicket.duration_secs)) * 100}%`,
                  background: "var(--accent)",
                }}
              />
            </div>
          </div>
        )}

        {protoMismatchPeer && status && (
          <div
            className="pl-panel-enter rounded-[12px] border px-3 py-2.5 text-[11.5px]"
            style={{
              borderColor: "var(--led-error)",
              background: "var(--led-error-soft)",
              color: "var(--led-error)",
            }}
          >
            <div className="flex items-center gap-1.5 font-semibold">
              <AlertTriangle size={13.5} strokeWidth={1.7} />
              <span>{t("peerVersion.protoMismatchTitle")}</span>
            </div>
            <div className="mt-1 opacity-90">
              {t("peerVersion.protoMismatchBody", {
                alias: protoMismatchPeer.alias,
                peerProto: protoMismatchPeer.peer_proto_version ?? "?",
                localProto: status.proto_version,
              })}
            </div>
            <div className="mt-2 flex items-center gap-1.5">
              <button
                onClick={handleCheckUpdatesAndPrompt}
                className="pl-press rounded-[7px] border border-[var(--led-error)] bg-[var(--bg-surface)] px-2.5 py-1 text-[11px] font-medium hover:opacity-85"
              >
                {t("peerVersion.updateBtn")}
              </button>
              {protoMismatchPeer.device_kind === "android" && (
                <button
                  onClick={() => setShowGetAndroid(true)}
                  className="pl-press rounded-[7px] border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2.5 py-1 text-[11px] font-medium text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
                >
                  {t("peerVersion.getAndroidBtn")}
                </button>
              )}
            </div>
          </div>
        )}

        {appMismatchPeer && status && (
          <div
            className="pl-panel-enter rounded-[12px] border px-3 py-2.5 text-[11.5px]"
            style={{
              borderColor: "var(--border-strong)",
              background: "var(--bg-surface)",
              color: "var(--ink-primary)",
            }}
          >
            <div className="flex items-center justify-between gap-2">
              <span className="flex items-center gap-1.5 text-[12px] font-semibold">
                <span className="led" style={{ background: "var(--led-mcp)" }} />
                {t("peerVersion.mismatchTitle")}
              </span>
              <button
                aria-label={t("common.close")}
                onClick={() => {
                  const pv = normVer(appMismatchPeer.peer_app_version);
                  setDismissedMismatchIds((prev) => ({
                    ...prev,
                    [appMismatchPeer.device_id]: pv,
                  }));
                }}
                className="pl-press rounded-[5px] p-0.5 text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
              >
                <X size={12.5} strokeWidth={1.7} />
              </button>
            </div>
            <div className="mt-1 text-[11px] text-[var(--ink-secondary)]">
              {t("peerVersion.mismatchBody", {
                alias: appMismatchPeer.alias,
                peer: normVer(appMismatchPeer.peer_app_version),
                local: normVer(status.app_version),
              })}
            </div>
            <div className="mt-2 flex items-center gap-1.5">
              <button
                onClick={handleCheckUpdatesAndPrompt}
                className="pl-press rounded-[7px] border border-[var(--border-strong)] bg-[var(--bg-canvas)] px-2.5 py-1 text-[11px] font-medium text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
              >
                {t("peerVersion.updateBtn")}
              </button>
              {appMismatchPeer.device_kind === "android" && (
                <button
                  onClick={() => setShowGetAndroid(true)}
                  className="pl-press rounded-[7px] border border-[var(--border)] bg-[var(--bg-canvas)] px-2.5 py-1 text-[11px] font-medium text-[var(--ink-secondary)] hover:border-[var(--border-strong)] hover:text-[var(--ink-primary)]"
                >
                  {t("peerVersion.getAndroidBtn")}
                </button>
              )}
            </div>
          </div>
        )}

        {status?.ipc_error && (
          <div
            className="rounded-[12px] border px-3 py-2 text-[11.5px]"
            style={{
              borderColor: "var(--led-error)",
              background: "var(--led-error-soft)",
              color: "var(--led-error)",
            }}
          >
            <div className="flex items-center gap-1.5 font-semibold">
              <AlertTriangle size={14} strokeWidth={1.7} />
              <span>{t("app.ipcErrorTitle")}</span>
            </div>
            <div data-selectable className="mono mt-1 break-words text-[10.5px] opacity-90">
              {status.ipc_error}
            </div>
          </div>
        )}

        {status?.storage_error && (
          <div
            className="rounded-[12px] border px-3 py-2.5 text-[11.5px]"
            style={{
              borderColor: "var(--led-error)",
              background: "var(--led-error-soft)",
              color: "var(--led-error)",
            }}
          >
            <div className="flex items-center gap-1.5 font-semibold">
              <AlertTriangle size={14} strokeWidth={1.7} />
              <span>{t("app.storageErrorTitle")}</span>
            </div>
            <div data-selectable className="mono mt-1 break-words text-[10.5px] opacity-90">
              {status.storage_error}
            </div>
            <div className="mt-2 flex items-center gap-1.5">
              <button
                onClick={async () => {
                  try {
                    await api.setReceiveRoot(status.receive_root);
                    showNotice(t("app.noticeRootRecovered"));
                    refresh();
                  } catch (e) {
                    showNotice(t("app.noticeRootRetryFailed", { err: String(e) }), true);
                  }
                }}
                className="rounded-[7px] border border-[var(--led-error)] bg-[var(--bg-surface)] px-2.5 py-1 text-[11px] font-medium hover:opacity-85"
              >
                {t("app.retryStorage")}
              </button>
              <button
                onClick={() => setShowSettings(true)}
                className="rounded-[7px] border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2.5 py-1 text-[11px] font-medium text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
              >
                {t("app.openSettings")}
              </button>
            </div>
          </div>
        )}

        {status?.settings_warning && (
          <div
            className="rounded-[12px] border px-3 py-2 text-[11.5px]"
            style={{
              borderColor: "var(--led-mcp)",
              background: "var(--led-mcp-soft)",
              color: "var(--led-mcp)",
            }}
          >
            <div className="flex items-center gap-1.5 font-semibold">
              <AlertTriangle size={14} strokeWidth={1.7} />
              <span>{t("app.settingsWarningTitle")}</span>
            </div>
            <div data-selectable className="mono mt-1 break-words text-[10.5px] opacity-90">
              {status.settings_warning}
            </div>
          </div>
        )}

        {showManual && (
          <div className="pl-panel-enter flex items-center gap-1.5 rounded-[12px] border border-[var(--border-strong)] bg-[var(--bg-surface)] p-2.5">
            <input
              autoFocus
              disabled={manualConnecting}
              value={manualAddr}
              onChange={(e) => setManualAddr(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  submitManualConnect();
                } else if (e.key === "Escape") {
                  setShowManual(false);
                }
              }}
              placeholder={t("app.manualPlaceholder")}
              className="mono min-w-0 flex-1 rounded-[8px] border border-[var(--border)] bg-[var(--bg-canvas)] px-2.5 py-1.5 text-[11.5px] text-[var(--ink-primary)] outline-none focus:border-[var(--border-strong)] disabled:opacity-50"
            />
            <button
              disabled={manualConnecting || !manualAddr.trim()}
              onClick={submitManualConnect}
              className="rounded-[8px] px-3 py-1.5 text-[11.5px] font-medium disabled:opacity-50"
              style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
            >
              {t("common.connect")}
            </button>
            <button
              aria-label={t("common.close")}
              onClick={() => setShowManual(false)}
              className="rounded-[7px] p-1 text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
            >
              <X size={14} />
            </button>
          </div>
        )}

        {toast && (
          <div
            data-selectable
            className="pl-panel-enter mono break-words rounded-[9px] px-3 py-2 text-[11px]"
            style={
              toast.isError
                ? {
                    background: "var(--led-error-soft)",
                    color: "var(--led-error)",
                    border: "1px solid var(--led-error)",
                  }
                : {
                    background: "var(--ink-primary)",
                    color: "var(--bg-canvas)",
                  }
            }
          >
            {toast.text}
          </div>
        )}

        <section>
          <div className="mb-2 flex items-center justify-between px-0.5">
            <span className="text-[11.5px] font-medium text-[var(--ink-secondary)]">
              {t("app.pairedDevices")}
            </span>
            <span className="mono text-[10.5px] text-[var(--ink-tertiary)]">
              {t("app.onlineRatio", {
                online: devices.filter((d) => d.online).length,
                total: devices.length,
              })}
            </span>
          </div>
          {devices.length === 0 ? (
            <div className="flex flex-col items-center rounded-[12px] border border-[var(--border)] bg-[var(--bg-surface)] px-5 py-7 text-center">
              <div className="flex h-10 w-10 items-center justify-center rounded-[10px] bg-[var(--accent-soft)] text-[var(--ink-secondary)]">
                <MonitorSmartphone size={19} strokeWidth={1.6} />
              </div>
              <div className="mt-3 text-[13.5px] font-semibold text-[var(--ink-primary)]">
                {t("app.noDevicesTitle")}
              </div>
              <div className="mt-1 max-w-[260px] text-[12px] leading-relaxed text-[var(--ink-secondary)]">
                {t("app.noDevicesHint")}
              </div>
              <button
                onClick={togglePairQr}
                className="mt-3 text-[12px] font-medium text-[var(--ink-primary)] hover:opacity-70"
              >
                {t("app.openPairQrLink")}
              </button>
            </div>
          ) : (
            <div className="space-y-2">
              {devices.map((dev) => (
                <DeviceCard
                  key={dev.device_id}
                  device={dev}
                  dragHover={dragHoverId === dev.device_id}
                  onDragEnter={() => setDragHoverId(dev.device_id)}
                  onDragLeave={() => setDragHoverId((cur) => (cur === dev.device_id ? null : cur))}
                  onDropFiles={() => showNotice(t("app.noticeDropExplorer"))}
                  onPickFiles={async () => {
                    try {
                      const paths = await api.pickFiles(t("dialogs.pickSendFiles"));
                      if (paths.length === 0) return;
                      const res = await api.sendFilesToDevice(dev.device_id, paths, "default");
                      if (res.skipped_count > 0) {
                        showNotice(
                          t("app.noticeSkippedFiles", {
                            sent: res.file_count,
                            skipped: res.skipped_count,
                            sample: res.skipped_sample ?? "",
                          })
                        );
                      } else {
                        showNotice(t("app.noticeSendingFiles", { count: res.file_count }));
                      }
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeSendFailed", { err: String(e) }), true);
                    }
                  }}
                  onPickFolder={async () => {
                    try {
                      const folder = await api.pickFolder(undefined, t("dialogs.pickSendFolder"));
                      if (!folder) return;
                      const res = await api.sendFilesToDevice(dev.device_id, [folder], "default");
                      if (res.skipped_count > 0) {
                        showNotice(
                          t("app.noticeSkippedFiles", {
                            sent: res.file_count,
                            skipped: res.skipped_count,
                            sample: res.skipped_sample ?? "",
                          })
                        );
                      } else {
                        showNotice(t("app.noticeSendingFolder"));
                      }
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeSendFailed", { err: String(e) }), true);
                    }
                  }}
                  onPickForInbox={async () => {
                    try {
                      const paths = await api.pickFiles(t("dialogs.pickSendFiles"));
                      if (paths.length === 0) return;
                      const res = await api.sendFilesToDevice(dev.device_id, paths, "agent_inbox");
                      if (res.skipped_count > 0) {
                        showNotice(
                          t("app.noticeSkippedFiles", {
                            sent: res.file_count,
                            skipped: res.skipped_count,
                            sample: res.skipped_sample ?? "",
                          })
                        );
                      } else {
                        showNotice(t("app.noticeSentInbox", { alias: dev.alias }));
                      }
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeSendFailed", { err: String(e) }), true);
                    }
                  }}
                  onSendClipboard={async () => {
                    try {
                      await api.sendClipboardText(dev.device_id);
                      showNotice(t("app.noticeClipboardSent", { alias: dev.alias }));
                    } catch (e) {
                      const errStr = String(e);
                      if (errStr.includes("CLIPBOARD_TOO_LARGE")) {
                        showNotice(t("app.noticeClipboardTooLarge"), true);
                      } else {
                        showNotice(t("app.noticeSendFailed", { err: errStr }), true);
                      }
                    }
                  }}
                  onToggleAgent={async () => {
                    try {
                      await api.setAgentSendAllowed(dev.device_id, !dev.agent_send_allowed);
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeActionFailed", { err: String(e) }), true);
                    }
                  }}
                  onToggleRemote={async () => {
                    try {
                      await api.setPeerRemoteControl(dev.device_id, !dev.remote_control_allowed);
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeActionFailed", { err: String(e) }), true);
                    }
                  }}
                  onReconnect={async () => {
                    try {
                      await api.reconnectPeer(dev.device_id);
                      showNotice(t("app.noticeReconnected", { alias: dev.alias }));
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeReconnectFailed", { err: String(e) }), true);
                    }
                  }}
                  onRevoke={async () => {
                    try {
                      await api.revokeDevice(dev.device_id);
                      showNotice(t("app.noticeRevoked", { alias: dev.alias }));
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeActionFailed", { err: String(e) }), true);
                    }
                  }}
                />
              ))}
            </div>
          )}
        </section>

        <section>
          <div className="mb-2 flex items-center justify-between px-0.5">
            <span className="text-[11.5px] font-medium text-[var(--ink-secondary)]">
              {t("app.recentTransfers")}
            </span>
            {transfers.length > 0 && (
              <span className="mono text-[10.5px] text-[var(--ink-tertiary)]">
                {t("common.recordsCount", { count: transfers.length })}
              </span>
            )}
          </div>
          {transfers.length === 0 ? (
            <div className="rounded-[12px] border border-[var(--border)] bg-[var(--bg-surface)] px-4 py-5 text-center text-[12px] text-[var(--ink-tertiary)]">
              {t("app.noTransfers")}
            </div>
          ) : (
            <div className="space-y-2">
              {transfers.slice(0, 20).map((row) => (
                <TransferRow
                  key={row.id}
                  row={row}
                  onOpen={(p) => {
                    api.revealPath(p).catch((e) =>
                      showNotice(t("app.noticeActionFailed", { err: String(e) }), true)
                    );
                  }}
                  onCancel={(id) => {
                    api.cancelTransfer(id).catch((e) =>
                      showNotice(t("app.noticeActionFailed", { err: String(e) }), true)
                    );
                  }}
                />
              ))}
            </div>
          )}
        </section>
      </main>

      <footer className="mono flex items-center justify-between border-t border-[var(--border)] bg-[var(--bg-surface)] px-4 py-2 text-[10px] text-[var(--ink-tertiary)]">
        <span className="flex items-center gap-1.5">
          <span
            className="led"
            style={{ background: status?.mcp_running ? "var(--led-mcp)" : "var(--led-offline)" }}
          />
          {status?.mcp_running ? t("app.mcpActiveFooter") : t("app.mcpOffFooter")}
        </span>
        <span>Noise_IK · ChaCha20 · BLAKE3</span>
      </footer>

      {modals}
    </div>
  );
}
