import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  ArrowDownLeft,
  ArrowUpRight,
  FolderOpen,
  Inbox,
  Monitor,
  Smartphone,
  X,
} from "lucide-react";
import { api } from "./lib/api";
import { formatBytes, formatEta, formatSpeed } from "./lib/format";
import type { PairedDeviceView, ToastState } from "./types";
import { PortalMark } from "./components/PortalMark";
import { useI18n } from "./i18n";

const EMPTY_TOAST: ToastState = {
  mode: "idle",
  pending_paths: [],
  summary_label: "",
  summary_count: 0,
  summary_bytes: 0,
  summary_size_capped: false,
  error: null,
  transfers: [],
};

export function ToastApp() {
  const { t } = useI18n();
  const [theme, setTheme] = useState<"light" | "dark">(() =>
    window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light"
  );
  const [state, setState] = useState<ToastState>(EMPTY_TOAST);
  const [devices, setDevices] = useState<PairedDeviceView[]>([]);
  const [busyDevice, setBusyDevice] = useState<string | null>(null);
  const cardRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
  }, [theme]);

  useEffect(() => {
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const onChange = (e: MediaQueryListEvent) => setTheme(e.matches ? "dark" : "light");
    mq.addEventListener("change", onChange);
    return () => mq.removeEventListener("change", onChange);
  }, []);

  useEffect(() => {
    let active = true;
    const syncInitial = async () => {
      try {
        const [ts, devs] = await Promise.all([api.getToastState(), api.listDevices()]);
        if (!active) return;
        setState(ts);
        setDevices(devs);
      } catch {
        // ignore startup race
      }
    };
    syncInitial();

    const unlisten = listen<ToastState>("toast-state", (e) => {
      setState(e.payload);
      if (e.payload.mode === "pick") {
        api.listDevices().then(setDevices).catch(() => {});
      }
    });

    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        api.toastDismiss();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      active = false;
      unlisten.then((fn) => fn());
      window.removeEventListener("keydown", onKey);
    };
  }, []);

  useEffect(() => {
    const raf = window.requestAnimationFrame(() => {
      const h = cardRef.current?.offsetHeight;
      if (h && h > 50) {
        api.toastResize(Math.min(460, Math.max(112, h + 2))).catch(() => {});
      }
    });
    return () => window.cancelAnimationFrame(raf);
  }, [state, devices, t]);

  useEffect(() => {
    if (state.mode !== "progress" || state.transfers.length === 0) return;
    const hasActive = state.transfers.some((tr) => tr.status === "in_progress");
    const hasError = state.transfers.some((tr) => tr.status === "failed");
    if (hasActive || hasError) return;
    const timer = window.setTimeout(() => {
      api.toastDismiss().catch(() => {});
    }, 3500);
    return () => window.clearTimeout(timer);
  }, [state]);

  const handleSelectDevice = async (deviceId: string, dest: "default" | "agent_inbox") => {
    if (busyDevice) return;
    setBusyDevice(`${deviceId}:${dest}`);
    try {
      await api.toastConfirmSend(deviceId, dest);
    } catch {
      // error is pushed back via toast-state
    } finally {
      setBusyDevice(null);
    }
  };

  const hasActive = state.transfers.some((tr) => tr.status === "in_progress");
  const hasError = state.transfers.some((tr) => tr.status === "failed");
  const allCancelled =
    state.transfers.length > 0 && state.transfers.every((tr) => tr.status === "cancelled");

  const headerTitle =
    state.mode === "pick"
      ? t("toast.pickTitle")
      : hasActive
        ? t("toast.sending")
        : hasError
          ? t("toast.error")
          : allCancelled
            ? t("toast.cancelled")
            : t("toast.done");

  const firstAgentDev = devices.find((d) => d.agent_send_allowed);
  const summaryDisplay = (() => {
    if (state.pending_paths.length > 1) {
      const first = state.pending_paths[0].split(/[\\/]/).pop() || state.pending_paths[0];
      return t("toast.summaryMulti", {
        first,
        count: state.pending_paths.length - 1,
        total: state.pending_paths.length,
      });
    }
    if (state.summary_label.endsWith(" (文件夹)")) {
      return t("toast.summaryFolder", {
        name: state.summary_label.slice(0, -" (文件夹)".length),
      });
    }
    return state.summary_label;
  })();

  return (
    <div className="h-full w-full overflow-hidden border border-[var(--border-strong)] bg-[var(--bg-surface)]">
      <div ref={cardRef} className="flex w-full flex-col">
        <header
          data-tauri-drag-region
          className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2.5"
        >
          <div data-tauri-drag-region className="flex items-center gap-2">
            <PortalMark size={20} />
            <span
              data-tauri-drag-region
              className="text-[12.5px] font-semibold tracking-[-0.01em] text-[var(--ink-primary)]"
            >
              {headerTitle}
            </span>
          </div>
          <div className="flex items-center gap-1.5">
            {state.mode === "pick" && state.summary_count > 0 && (
              <span className="mono rounded-[5px] border border-[var(--border)] bg-[var(--bg-canvas)] px-1.5 py-0.5 text-[10px] text-[var(--ink-secondary)]">
                {formatBytes(state.summary_bytes)}
                {state.summary_size_capped ? "+" : ""}
              </span>
            )}
            <button
              title={t("common.close")}
              onClick={() => api.toastDismiss()}
              className="flex h-6 w-6 items-center justify-center rounded-[6px] text-[var(--ink-tertiary)] transition-colors hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
            >
              <X size={13} strokeWidth={1.7} />
            </button>
          </div>
        </header>

        <div className="space-y-2 p-3">
          {state.mode === "pick" ? (
            <>
              <div className="truncate rounded-[8px] border border-[var(--border)] bg-[var(--bg-canvas)] px-2.5 py-1.5 text-[11.5px] text-[var(--ink-secondary)]">
                {summaryDisplay}
              </div>

              {state.error && (
                <div
                  className="mono rounded-[8px] px-2.5 py-1.5 text-[10.5px]"
                  style={{
                    background: "var(--led-error-soft)",
                    color: "var(--led-error)",
                  }}
                >
                  {state.error}
                </div>
              )}

              {firstAgentDev && (
                <button
                  onClick={() => handleSelectDevice(firstAgentDev.device_id, "agent_inbox")}
                  disabled={busyDevice !== null}
                  className="flex w-full items-center gap-2.5 rounded-[10px] border px-3 py-2 text-left transition-opacity hover:opacity-90 disabled:opacity-50"
                  style={{
                    borderColor: "rgba(212, 148, 58, 0.45)",
                    background: "var(--led-mcp-soft)",
                  }}
                >
                  <div className="flex h-7 w-7 shrink-0 items-center justify-center rounded-[7px] bg-[var(--bg-surface)]">
                    <Inbox size={14} strokeWidth={1.6} style={{ color: "var(--led-mcp)" }} />
                  </div>
                  <div className="min-w-0 flex-1">
                    <div className="truncate text-[12px] font-semibold text-[var(--ink-primary)]">
                      {firstAgentDev.alias} · Agent Inbox
                    </div>
                    <div className="mono text-[9.5px] text-[var(--ink-secondary)]">
                      {t("toast.inboxSubtitle")}
                    </div>
                  </div>
                </button>
              )}

              {devices.length === 0 ? (
                <div className="rounded-[10px] border border-[var(--border)] bg-[var(--bg-canvas)] px-3 py-4 text-center text-[11.5px] text-[var(--ink-tertiary)]">
                  {t("toast.noDevices")}
                </div>
              ) : (
                <div className="max-h-[240px] space-y-1.5 overflow-y-auto pr-0.5">
                  {devices.map((dev) => (
                    <button
                      key={dev.device_id}
                      onClick={() => handleSelectDevice(dev.device_id, "default")}
                      disabled={busyDevice !== null}
                      className="flex w-full items-center gap-2.5 rounded-[10px] border border-[var(--border)] bg-[var(--bg-canvas)] px-3 py-2 text-left transition-colors hover:border-[var(--border-strong)] hover:bg-[var(--bg-tint)] disabled:opacity-50"
                    >
                      <div className="relative h-7 w-7 shrink-0">
                        <div className="flex h-full w-full items-center justify-center rounded-[7px] border border-[var(--border)] bg-[var(--bg-surface)] text-[var(--ink-secondary)]">
                          {dev.device_kind === "android" ? (
                            <Smartphone size={14} strokeWidth={1.6} />
                          ) : (
                            <Monitor size={14} strokeWidth={1.6} />
                          )}
                        </div>
                        <span
                          className="absolute -bottom-0.5 -right-0.5 h-2 w-2 rounded-full border-[1.5px]"
                          style={{
                            background: dev.online ? "var(--led-online)" : "var(--led-offline)",
                            borderColor: "var(--bg-canvas)",
                          }}
                        />
                      </div>
                      <span className="min-w-0 flex-1 truncate text-[12.5px] font-medium text-[var(--ink-primary)]">
                        {dev.alias}
                      </span>
                      <span className="mono text-[10px] text-[var(--ink-tertiary)]">
                        {dev.short_fingerprint}
                      </span>
                    </button>
                  ))}
                </div>
              )}
            </>
          ) : (
            <div className="space-y-1.5">
              {state.transfers.map((row) => {
                const pct =
                  row.status === "completed"
                    ? 100
                    : row.bytes_total && row.bytes_total > 0
                      ? Math.min(100, (row.bytes_done / row.bytes_total) * 100)
                      : row.status === "in_progress"
                        ? 25
                        : 0;
                const barColor =
                  row.status === "failed" || row.status === "cancelled"
                    ? "var(--led-error)"
                    : row.source === "mcp"
                      ? "var(--led-mcp)"
                      : row.status === "completed"
                        ? "var(--led-online)"
                        : "var(--accent)";
                const ok = row.status === "completed";

                return (
                  <div
                    key={row.id}
                    className="relative overflow-hidden rounded-[10px] border border-[var(--border)] bg-[var(--bg-canvas)] px-3 py-2"
                  >
                    {row.status === "in_progress" && (
                      <div
                        className="pointer-events-none absolute inset-y-0 left-0 transition-[width] duration-150"
                        style={{ width: `${pct}%`, background: "var(--bg-progress)" }}
                      />
                    )}
                    <div className="relative flex items-center gap-2.5">
                      <div className="flex h-7 w-7 shrink-0 items-center justify-center rounded-[7px] border border-[var(--border)] bg-[var(--bg-surface)] text-[var(--ink-secondary)]">
                        {row.direction === "send" ? (
                          <ArrowUpRight size={13} strokeWidth={1.6} />
                        ) : (
                          <ArrowDownLeft size={13} strokeWidth={1.6} />
                        )}
                      </div>
                      <div className="min-w-0 flex-1">
                        <div className="flex items-center gap-1.5">
                          <span className="truncate text-[12px] font-medium text-[var(--ink-primary)]">
                            {row.file_name}
                          </span>
                          {row.destination === "agent_inbox" && (
                            <span className="mono rounded-[4px] border border-[var(--border)] px-1 text-[9px] text-[var(--ink-secondary)]">
                              inbox
                            </span>
                          )}
                        </div>
                        <div className="mono flex items-center gap-1.5 text-[10px] text-[var(--ink-tertiary)]">
                          <span>{row.peer_alias}</span>
                          <span>·</span>
                          <span>
                            {row.bytes_total !== null
                              ? `${formatBytes(row.bytes_done)} / ${formatBytes(row.bytes_total)}`
                              : formatBytes(row.bytes_done)}
                          </span>
                          {row.status === "in_progress" && (
                            <>
                              <span>·</span>
                              <span className="text-[var(--ink-secondary)]">
                                {formatSpeed(row.speed_bps)}
                              </span>
                              <span>{formatEta(row.eta_secs)}</span>
                            </>
                          )}
                        </div>
                        {row.error && (
                          <div
                            className="mono mt-0.5 truncate text-[10px]"
                            style={{ color: "var(--led-error)" }}
                            title={row.error}
                          >
                            {row.error}
                          </div>
                        )}
                      </div>

                      <div className="flex shrink-0 items-center gap-1">
                        {row.status === "in_progress" && row.direction === "send" && (
                          <button
                            title={t("toast.cancelBtn")}
                            onClick={() => api.cancelTransfer(row.id)}
                            className="rounded-[6px] border border-[var(--border)] bg-[var(--bg-surface)] px-1.5 py-0.5 text-[10px] text-[var(--ink-secondary)] hover:border-[var(--border-strong)] hover:text-[var(--ink-primary)]"
                          >
                            {t("toast.cancelBtn")}
                          </button>
                        )}
                        {ok && row.final_path && (
                          <button
                            title={t("toast.revealBtn")}
                            onClick={() => api.revealPath(row.final_path!)}
                            className="rounded-[6px] p-1 text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
                          >
                            <FolderOpen size={13} strokeWidth={1.6} />
                          </button>
                        )}
                        {row.status !== "in_progress" && (
                          <span
                            className="mono rounded-[5px] px-1.5 py-0.5 text-[9.5px] font-medium"
                            style={{
                              background: ok ? "var(--led-online-soft)" : "var(--led-error-soft)",
                              color: ok ? "var(--led-online)" : "var(--led-error)",
                            }}
                          >
                            {ok
                              ? `${Math.round(pct)}%`
                              : row.status === "cancelled"
                                ? t("toast.badgeCancel")
                                : t("toast.badgeFailed")}
                          </span>
                        )}
                      </div>
                    </div>
                    <div
                      className="absolute bottom-0 left-0 h-[2px] transition-[width] duration-150"
                      style={{ width: `${pct}%`, background: barColor }}
                    />
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
