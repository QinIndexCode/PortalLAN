import { useCallback, useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { QrCode, Settings, Sun, Moon, Link2, X, Minus, MonitorSmartphone } from "lucide-react";
import { api } from "./lib/api";
import { useI18n } from "./i18n";
import type {
  AuditLogView,
  LocalNodeStatus,
  McpConfirmPayload,
  PairedDeviceView,
  QrTicketView,
  SasConfirmPayload,
  TransferRowView,
} from "./types";
import { PortalMark } from "./components/PortalMark";
import { QrBox } from "./components/QrBox";
import { DeviceCard } from "./components/DeviceCard";
import { TransferRow } from "./components/TransferRow";
import { McpConfirmModal } from "./components/McpConfirmModal";
import { SasConfirmModal } from "./components/SasConfirmModal";
import { SettingsDrawer } from "./components/SettingsDrawer";

export default function App() {
  const { t } = useI18n();
  const [theme, setTheme] = useState<"light" | "dark">(() =>
    window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light"
  );
  const [status, setStatus] = useState<LocalNodeStatus | null>(null);
  const [devices, setDevices] = useState<PairedDeviceView[]>([]);
  const [transfers, setTransfers] = useState<TransferRowView[]>([]);
  const [audits, setAudits] = useState<AuditLogView[]>([]);
  const [showSettings, setShowSettings] = useState(false);

  const [qrTicket, setQrTicket] = useState<QrTicketView | null>(null);
  const [pairRemaining, setPairRemaining] = useState(0);
  const [manualAddr, setManualAddr] = useState("");
  const [showManual, setShowManual] = useState(false);
  const [dragHoverId, setDragHoverId] = useState<string | null>(null);
  const [toast, setToast] = useState<string | null>(null);
  const [mcpConfirm, setMcpConfirm] = useState<McpConfirmPayload | null>(null);
  const [sasConfirm, setSasConfirm] = useState<SasConfirmPayload | null>(null);

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
  }, [theme]);

  const showNotice = useCallback((text: string) => {
    setToast(text);
    window.setTimeout(() => setToast((cur) => (cur === text ? null : cur)), 2400);
  }, []);

  const refresh = useCallback(async () => {
    try {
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
    } catch {
      // ignore during startup/shutdown race
    }
  }, []);

  useEffect(() => {
    refresh();
    const poll = window.setInterval(refresh, 1200);
    const unlistenConfirm = listen<McpConfirmPayload>("mcp-confirm-request", (e) => {
      setMcpConfirm(e.payload);
    });
    const unlistenSas = listen<SasConfirmPayload>("sas-confirm-request", (e) => {
      setSasConfirm(e.payload);
    });
    const unlistenRefresh = listen("state-updated", () => {
      refresh();
    });
    const unlistenToast = listen<{ transfers?: TransferRowView[] }>("toast-state", (e) => {
      const updated = e.payload?.transfers;
      if (!updated || updated.length === 0) return;
      setTransfers((prev) => {
        const next = [...prev];
        for (const item of updated) {
          const idx = next.findIndex((r) => r.id === item.id);
          if (idx >= 0) {
            next[idx] = item;
          } else {
            next.unshift(item);
          }
        }
        return next;
      });
    });
    return () => {
      window.clearInterval(poll);
      unlistenConfirm.then((fn) => fn());
      unlistenSas.then((fn) => fn());
      unlistenRefresh.then((fn) => fn());
      unlistenToast.then((fn) => fn());
    };
  }, [refresh]);

  useEffect(() => {
    let cleanup: (() => void) | undefined;
    try {
      getCurrentWebview()
        .onDragDropEvent(async (event) => {
          const payload = event.payload;
          if (payload.type === "over") {
            const el = document.elementFromPoint(payload.position.x, payload.position.y);
            const card = el?.closest("[data-device-id]") as HTMLElement | null;
            setDragHoverId(card?.dataset.deviceId ?? null);
          } else if (payload.type === "leave") {
            setDragHoverId(null);
          } else if (payload.type === "drop") {
            const el = document.elementFromPoint(payload.position.x, payload.position.y);
            const card = el?.closest("[data-device-id]") as HTMLElement | null;
            const targetId = card?.dataset.deviceId;
            setDragHoverId(null);
            if (targetId && payload.paths.length > 0) {
              try {
                await api.sendFilesToDevice(targetId, payload.paths, "default");
                showNotice(t("app.noticeSendingFiles", { count: payload.paths.length }));
                refresh();
              } catch (err) {
                showNotice(t("app.noticeSendFailed", { err: String(err) }));
              }
            }
          }
        })
        .then((fn) => {
          cleanup = fn;
        })
        .catch(() => {});
    } catch {
      // outside Tauri webview
    }
    return () => {
      if (cleanup) cleanup();
    };
  }, [refresh, showNotice, t]);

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
    if (qrTicket) {
      await api.closePairing();
      setQrTicket(null);
      return;
    }
    const ticket = await api.openPairingQr();
    setQrTicket(ticket);
  };

  if (showSettings && status) {
    return (
      <div className="h-full border border-[var(--border-strong)] bg-[var(--bg-canvas)]">
        <SettingsDrawer
          status={status}
          audits={audits}
          onClose={() => setShowSettings(false)}
          onRefresh={refresh}
        />
      </div>
    );
  }

  return (
    <div className="flex h-full flex-col border border-[var(--border-strong)] bg-[var(--bg-canvas)]">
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
            onClick={() => setTheme((cur) => (cur === "dark" ? "light" : "dark"))}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] border border-[var(--border)] bg-[var(--bg-canvas)] text-[var(--ink-secondary)] transition-colors hover:border-[var(--border-strong)] hover:text-[var(--ink-primary)]"
          >
            {theme === "dark" ? <Sun size={14} strokeWidth={1.6} /> : <Moon size={14} strokeWidth={1.6} />}
          </button>
          <button
            title={t("common.settings")}
            onClick={() => setShowSettings(true)}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] border border-[var(--border)] bg-[var(--bg-canvas)] text-[var(--ink-secondary)] transition-colors hover:border-[var(--border-strong)] hover:text-[var(--ink-primary)]"
          >
            <Settings size={14} strokeWidth={1.6} />
          </button>
          <span className="mx-1 h-4 w-px bg-[var(--border)]" />
          <button
            title={t("common.minimize")}
            onClick={() => getCurrentWindow().minimize()}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] text-[var(--ink-tertiary)] transition-colors hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
          >
            <Minus size={14} strokeWidth={1.6} />
          </button>
          <button
            title={t("common.hideToTray")}
            onClick={() => api.hideWindow()}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] text-[var(--ink-tertiary)] transition-colors hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
          >
            <X size={14} strokeWidth={1.6} />
          </button>
        </div>
      </header>

      <main className="scroll-area flex-1 space-y-3.5 p-4">
        <div className="flex gap-2">
          <button
            onClick={togglePairQr}
            className="flex h-10 flex-[1.2] items-center justify-center gap-2 rounded-[8px] text-[12.5px] font-medium transition-opacity hover:opacity-90"
            style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
          >
            <QrCode size={15} strokeWidth={1.7} />
            {qrTicket
              ? t("app.closePair", { secs: String(pairRemaining).padStart(2, "0") })
              : t("app.pairQr")}
          </button>
          <button
            onClick={() => setShowManual((v) => !v)}
            className="flex h-10 flex-1 items-center justify-center gap-1.5 rounded-[8px] border border-[var(--border-strong)] bg-[var(--bg-surface)] text-[12.5px] font-medium text-[var(--ink-primary)] transition-colors hover:bg-[var(--bg-tint)]"
          >
            <Link2 size={15} strokeWidth={1.6} />
            {t("app.directIp")}
          </button>
        </div>

        {qrTicket && (
          <div className="overflow-hidden rounded-[12px] border border-[var(--border-strong)] bg-[var(--bg-surface)]">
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

        {showManual && (
          <div className="flex items-center gap-1.5 rounded-[12px] border border-[var(--border-strong)] bg-[var(--bg-surface)] p-2.5">
            <input
              value={manualAddr}
              onChange={(e) => setManualAddr(e.target.value)}
              placeholder={t("app.manualPlaceholder")}
              className="mono min-w-0 flex-1 rounded-[8px] border border-[var(--border)] bg-[var(--bg-canvas)] px-2.5 py-1.5 text-[11.5px] text-[var(--ink-primary)] outline-none focus:border-[var(--border-strong)]"
            />
            <button
              onClick={async () => {
                try {
                  const res = await api.connectManual(manualAddr.trim(), true);
                  showNotice(res);
                  setShowManual(false);
                  setManualAddr("");
                  refresh();
                } catch (e) {
                  showNotice(t("app.noticeConnectFailed", { err: String(e) }));
                }
              }}
              className="rounded-[8px] px-3 py-1.5 text-[11.5px] font-medium"
              style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
            >
              {t("common.connect")}
            </button>
            <button
              onClick={() => setShowManual(false)}
              className="rounded-[7px] p-1 text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
            >
              <X size={14} />
            </button>
          </div>
        )}

        {toast && (
          <div className="mono rounded-[9px] bg-[var(--ink-primary)] px-3 py-2 text-[11px] text-[var(--bg-canvas)]">
            {toast}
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
                      const paths = await api.pickFiles();
                      if (paths.length === 0) return;
                      await api.sendFilesToDevice(dev.device_id, paths, "default");
                      showNotice(t("app.noticeSendingFiles", { count: paths.length }));
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeSendFailed", { err: String(e) }));
                    }
                  }}
                  onPickFolder={async () => {
                    try {
                      const folder = await api.pickFolder(undefined, t("dialogs.pickSendFolder"));
                      if (!folder) return;
                      await api.sendFilesToDevice(dev.device_id, [folder], "default");
                      showNotice(t("app.noticeSendingFolder"));
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeSendFailed", { err: String(e) }));
                    }
                  }}
                  onPickForInbox={async () => {
                    try {
                      const paths = await api.pickFiles();
                      if (paths.length === 0) return;
                      await api.sendFilesToDevice(dev.device_id, paths, "agent_inbox");
                      showNotice(t("app.noticeSentInbox", { alias: dev.alias }));
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeSendFailed", { err: String(e) }));
                    }
                  }}
                  onSendClipboard={async () => {
                    try {
                      await api.sendClipboardText(dev.device_id);
                      showNotice(t("app.noticeClipboardSent", { alias: dev.alias }));
                    } catch (e) {
                      showNotice(t("app.noticeSendFailed", { err: String(e) }));
                    }
                  }}
                  onToggleAgent={async () => {
                    await api.setAgentSendAllowed(dev.device_id, !dev.agent_send_allowed);
                    refresh();
                  }}
                  onReconnect={async () => {
                    try {
                      await api.reconnectPeer(dev.device_id);
                      showNotice(t("app.noticeReconnected", { alias: dev.alias }));
                      refresh();
                    } catch (e) {
                      showNotice(t("app.noticeReconnectFailed", { err: String(e) }));
                    }
                  }}
                  onRevoke={async () => {
                    await api.revokeDevice(dev.device_id);
                    showNotice(t("app.noticeRevoked", { alias: dev.alias }));
                    refresh();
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
                  onOpen={(p) => api.revealPath(p)}
                  onCancel={(id) => api.cancelTransfer(id)}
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

      {mcpConfirm && (
        <McpConfirmModal
          request={mcpConfirm}
          onRespond={async (allow) => {
            const id = mcpConfirm.request_id;
            setMcpConfirm(null);
            await api.respondMcpConfirm(id, allow);
          }}
        />
      )}

      {sasConfirm && (
        <SasConfirmModal
          request={sasConfirm}
          onRespond={async (allow) => {
            const id = sasConfirm.request_id;
            setSasConfirm(null);
            await api.respondSasConfirm(id, allow);
          }}
        />
      )}
    </div>
  );
}
