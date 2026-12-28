import { useEffect, useState } from "react";
import {
  ArrowLeft,
  Copy,
  Trash2,
  Check,
  HardDrive,
  Shield,
  Bot,
  Minus,
  X,
  FolderOpen,
  FolderPlus,
  ExternalLink,
} from "lucide-react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { AuditLogView, LocalNodeStatus } from "../types";
import { formatBytes, formatClock } from "../lib/format";
import { api } from "../lib/api";
import { useI18n } from "../i18n";

interface SettingsDrawerProps {
  status: LocalNodeStatus;
  audits: AuditLogView[];
  onClose: () => void;
  onRefresh: () => void;
}

export function SettingsDrawer({ status, audits, onClose, onRefresh }: SettingsDrawerProps) {
  const { locale, setLocale, supportedLocales, t } = useI18n();
  const [recvInput, setRecvInput] = useState(status.receive_root);
  const [whitelistText, setWhitelistText] = useState(status.whitelist.join("\n"));
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [msg, setMsg] = useState<string | null>(null);

  useEffect(() => {
    setRecvInput(status.receive_root);
  }, [status.receive_root]);

  const browseReceiveRoot = async () => {
    const picked = await api.pickFolder(recvInput || status.receive_root, t("dialogs.pickReceiveRoot"));
    if (picked) {
      await applyReceiveRoot(picked);
    }
  };

  const addWhitelistFolder = async () => {
    const picked = await api.pickFolder(undefined, t("dialogs.pickWhitelist"));
    if (!picked) return;
    const current = whitelistText
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean);
    if (!current.some((d) => d.toLowerCase() === picked.toLowerCase())) {
      current.push(picked);
      setWhitelistText(current.join("\n"));
      await api.setWhitelist(current);
      setMsg(t("settings.msgWhitelistAdded", { path: picked }));
      onRefresh();
    } else {
      setMsg(t("settings.msgWhitelistExists"));
    }
  };

  const copyText = async (key: string, value: string) => {
    await navigator.clipboard.writeText(value);
    setCopiedKey(key);
    window.setTimeout(() => setCopiedKey(null), 1500);
  };

  const applyReceiveRoot = async (target: string) => {
    setMsg(null);
    try {
      await api.setReceiveRoot(target);
      setRecvInput(target);
      setMsg(t("settings.msgRootUpdated"));
      onRefresh();
    } catch (e) {
      setMsg(t("settings.msgRootFailed", { err: String(e) }));
    }
  };

  const saveWhitelist = async () => {
    const dirs = whitelistText
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean);
    await api.setWhitelist(dirs);
    setMsg(t("settings.msgWhitelistSaved", { count: dirs.length }));
    onRefresh();
  };

  const usedRatio =
    status.volume_total_bytes > 0
      ? Math.min(
          100,
          Math.max(
            0,
            ((status.volume_total_bytes - status.volume_free_bytes) / status.volume_total_bytes) * 100
          )
        )
      : 0;

  return (
    <div className="flex h-full flex-col bg-[var(--bg-canvas)]">
      <div
        data-tauri-drag-region
        className="flex items-center justify-between border-b border-[var(--border)] bg-[var(--bg-surface)] px-4 py-3"
      >
        <button
          onClick={onClose}
          className="flex items-center gap-1.5 text-[13.5px] font-semibold text-[var(--ink-primary)] hover:opacity-75"
        >
          <ArrowLeft size={15} strokeWidth={1.7} />
          {t("settings.title")}
        </button>
        <div className="flex items-center gap-1">
          <span data-tauri-drag-region className="mono mr-2 text-[10.5px] text-[var(--ink-tertiary)]">
            {status.short_fingerprint} · :{status.listen_port}
          </span>
          <button
            title={t("common.minimize")}
            onClick={() => getCurrentWindow().minimize()}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
          >
            <Minus size={14} strokeWidth={1.6} />
          </button>
          <button
            title={t("common.hideToTray")}
            onClick={() => api.hideWindow()}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
          >
            <X size={14} strokeWidth={1.6} />
          </button>
        </div>
      </div>

      <div className="scroll-area flex-1 space-y-3 p-4">
        {msg && (
          <div className="rounded-[10px] border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-2 text-[12px] text-[var(--ink-primary)]">
            {msg}
          </div>
        )}

        <div className="px-1 text-[11.5px] font-medium text-[var(--ink-secondary)]">
          {t("settings.sectionStorage")}
        </div>
        <section className="rounded-[12px] border border-[var(--border)] bg-[var(--bg-surface)] p-3.5">
          <div className="flex items-center justify-between">
            <span className="flex items-center gap-1.5 text-[12.5px] font-medium text-[var(--ink-primary)]">
              <HardDrive size={14} strokeWidth={1.6} />
              {t("settings.receiveRoot")}
            </span>
            <span className="mono text-[10.5px] text-[var(--ink-secondary)]">
              {t("settings.availableSpace", { size: formatBytes(status.volume_free_bytes) })}
            </span>
          </div>
          {status.storage_error && (
            <div className="mt-2 rounded-[8px] border border-[var(--led-error)] px-2.5 py-1.5 text-[11.5px] text-[var(--led-error)]">
              {status.storage_error}
            </div>
          )}
          {status.alternate_drive_root && (
            <div className="mt-2 flex items-center justify-between gap-2 rounded-[8px] border border-[var(--border-strong)] bg-[var(--bg-canvas)] px-2.5 py-1.5 text-[11px]">
              <span className="text-[var(--ink-secondary)]">
                {t("settings.lowSpaceTip")}
                <span className="mono text-[var(--ink-primary)]">{status.alternate_drive_root}</span>
              </span>
              <button
                onClick={() => applyReceiveRoot(status.alternate_drive_root!)}
                className="shrink-0 rounded-[6px] px-2 py-0.5 text-[10.5px] font-medium"
                style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
              >
                {t("common.switch")}
              </button>
            </div>
          )}
          <div className="mt-2.5 flex gap-1.5">
            <input
              value={recvInput}
              onChange={(e) => setRecvInput(e.target.value)}
              title={recvInput}
              className="mono min-w-0 flex-1 rounded-[8px] border border-[var(--border)] bg-[var(--bg-canvas)] px-2.5 py-1.5 text-[11px] text-[var(--ink-primary)] outline-none focus:border-[var(--border-strong)]"
            />
            {recvInput.trim() !== status.receive_root && (
              <button
                onClick={() => applyReceiveRoot(recvInput.trim())}
                className="shrink-0 rounded-[8px] px-2.5 py-1 text-[11.5px] font-medium"
                style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
              >
                {t("common.apply")}
              </button>
            )}
            <button
              onClick={browseReceiveRoot}
              title={t("dialogs.pickReceiveRoot")}
              className="flex shrink-0 items-center gap-1 rounded-[8px] border border-[var(--border-strong)] bg-[var(--bg-canvas)] px-2.5 py-1 text-[11.5px] font-medium text-[var(--ink-primary)] transition-colors hover:bg-[var(--bg-tint)]"
            >
              <FolderOpen size={13} strokeWidth={1.6} />
              {t("common.select")}
            </button>
            <button
              onClick={() => api.openPath(status.receive_root)}
              title={t("settings.openReceiveDirTitle")}
              className="flex w-8 shrink-0 items-center justify-center rounded-[8px] border border-[var(--border)] bg-[var(--bg-canvas)] text-[var(--ink-secondary)] transition-colors hover:border-[var(--border-strong)] hover:text-[var(--ink-primary)]"
            >
              <ExternalLink size={13} strokeWidth={1.6} />
            </button>
          </div>
          <div className="mt-2.5 h-[3px] w-full overflow-hidden rounded-full bg-[var(--bg-tint)]">
            <div
              className="h-full"
              style={{ width: `${usedRatio}%`, background: "var(--ink-primary)" }}
            />
          </div>
          <div className="mt-2 flex items-center justify-between text-[11px] text-[var(--ink-tertiary)]">
            <span className="mono">{t("settings.watermark", { size: formatBytes(status.watermark_bytes) })}</span>
            <button
              onClick={async () => {
                const r = await api.cleanupOrphans();
                setMsg(
                  t("settings.msgCleaned", {
                    count: r.removed_files,
                    size: formatBytes(r.freed_bytes),
                  })
                );
                onRefresh();
              }}
              className="mono flex items-center gap-1 text-[var(--ink-secondary)] hover:text-[var(--ink-primary)]"
            >
              <Trash2 size={11} />
              {t("settings.cleanup", { size: formatBytes(status.reclaimable_orphan_bytes) })}
            </button>
          </div>
        </section>

        <div className="px-1 pt-1 text-[11.5px] font-medium text-[var(--ink-secondary)]">
          {t("settings.sectionMcp")}
        </div>
        <section className="rounded-[12px] border border-[var(--border)] bg-[var(--bg-surface)] p-3.5">
          <div className="flex items-center justify-between">
            <span className="flex items-center gap-1.5 text-[12.5px] font-medium text-[var(--ink-primary)]">
              <Bot size={14} strokeWidth={1.6} />
              {t("settings.mcpService")}
            </span>
            <span className="mono flex items-center gap-1.5 text-[10.5px] text-[var(--ink-secondary)]">
              <span
                className="led"
                style={{
                  background: status.mcp_running ? "var(--led-mcp)" : "var(--led-offline)",
                }}
              />
              {status.mcp_running ? t("settings.mcpActive") : t("settings.mcpOff")}
            </span>
          </div>
          <div className="mt-2 flex gap-1.5">
            <button
              onClick={async () => {
                const snippet = await api.copyBridgeConfig();
                await copyText("bridge", snippet);
              }}
              className="flex items-center gap-1 rounded-[8px] border border-[var(--border-strong)] bg-[var(--bg-canvas)] px-2.5 py-1 text-[11.5px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
            >
              {copiedKey === "bridge" ? <Check size={12} /> : <Copy size={12} />}
              {t("settings.copyBridge")}
            </button>
            <button
              onClick={async () => {
                await api.clearHistory();
                setMsg(t("settings.msgHistoryCleared"));
                onRefresh();
              }}
              className="rounded-[8px] border border-[var(--border)] px-2.5 py-1 text-[11.5px] text-[var(--ink-secondary)] hover:bg-[var(--bg-tint)]"
            >
              {t("settings.clearHistory")}
            </button>
          </div>
          <div className="mt-3 flex items-center justify-between gap-2">
            <label className="text-[11.5px] text-[var(--ink-secondary)]">
              {t("settings.whitelistLabel")}
            </label>
            <button
              onClick={addWhitelistFolder}
              className="flex shrink-0 items-center gap-1 rounded-[7px] border border-[var(--border-strong)] bg-[var(--bg-canvas)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
            >
              <FolderPlus size={12} strokeWidth={1.6} />
              {t("settings.addDir")}
            </button>
          </div>
          <textarea
            rows={3}
            value={whitelistText}
            onChange={(e) => setWhitelistText(e.target.value)}
            placeholder="D:\Projects\Output"
            className="mono mt-1.5 w-full rounded-[8px] border border-[var(--border)] bg-[var(--bg-canvas)] p-2 text-[10.5px] text-[var(--ink-primary)] outline-none focus:border-[var(--border-strong)]"
          />
          <button
            onClick={saveWhitelist}
            className="mt-2 rounded-[8px] px-3 py-1 text-[11.5px] font-medium"
            style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
          >
            {t("settings.saveWhitelist")}
          </button>
        </section>

        <div className="px-1 pt-1 text-[11.5px] font-medium text-[var(--ink-secondary)]">
          {t("settings.sectionSystem")}
        </div>
        <section className="overflow-hidden rounded-[12px] border border-[var(--border)] bg-[var(--bg-surface)]">
          <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2.5 text-[12.5px]">
            <span className="text-[var(--ink-primary)]">{t("settings.language")}</span>
            <select
              value={locale}
              onChange={(e) => setLocale(e.target.value)}
              className="rounded-[7px] border border-[var(--border-strong)] bg-[var(--bg-canvas)] px-2 py-1 text-[11.5px] text-[var(--ink-primary)] outline-none"
            >
              {supportedLocales.map((l) => (
                <option key={l.code} value={l.code}>
                  {l.nativeName}
                </option>
              ))}
            </select>
          </div>
          <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2.5 text-[12.5px]">
            <div>
              <div className="text-[var(--ink-primary)]">{t("settings.contextMenu")}</div>
              <div className="text-[10.5px] text-[var(--ink-tertiary)]">
                {t("settings.contextMenuHint")}
              </div>
            </div>
            <input
              type="checkbox"
              style={{ accentColor: "var(--accent)" }}
              checked={status.context_menu_enabled}
              onChange={async (e) => {
                await api.setContextMenu(e.target.checked);
                onRefresh();
              }}
            />
          </div>
          <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2.5 text-[12.5px]">
            <span className="text-[var(--ink-primary)]">{t("settings.autoStart")}</span>
            <input
              type="checkbox"
              style={{ accentColor: "var(--accent)" }}
              checked={status.auto_start_enabled}
              onChange={async (e) => {
                await api.setAutoStart(e.target.checked);
                onRefresh();
              }}
            />
          </div>
          <div className="flex items-center justify-between border-b border-[var(--border)] px-3.5 py-2.5 text-[12.5px]">
            <span className="text-[var(--ink-primary)]">{t("settings.stealthMode")}</span>
            <input
              type="checkbox"
              style={{ accentColor: "var(--accent)" }}
              checked={status.stealth_mode}
              onChange={async (e) => {
                await api.setStealthMode(e.target.checked);
                onRefresh();
              }}
            />
          </div>
          <div className="px-3.5 py-2.5">
            <button
              onClick={() => copyText("fw", status.firewall_command)}
              className="flex items-center gap-1.5 text-[12px] text-[var(--ink-primary)] hover:opacity-75"
            >
              {copiedKey === "fw" ? <Check size={13} /> : <Shield size={13} strokeWidth={1.6} />}
              {t("settings.copyFirewall")}
            </button>
          </div>
        </section>

        <section className="rounded-[12px] border border-[var(--border)] bg-[var(--bg-surface)] p-3.5">
          <div className="text-[12px] font-medium text-[var(--ink-primary)]">
            {t("settings.auditTitle", { count: audits.length })}
          </div>
          <div className="mt-2 space-y-1">
            {audits.length === 0 ? (
              <div className="text-[11px] text-[var(--ink-tertiary)]">{t("settings.auditEmpty")}</div>
            ) : (
              audits.slice(0, 12).map((a) => (
                <div
                  key={a.id}
                  className="mono flex items-center justify-between gap-2 border-b border-[var(--border)] pb-1 text-[10px] last:border-b-0"
                >
                  <span className="truncate text-[var(--ink-primary)]">
                    {formatClock(a.ts_unix)} {a.tool_name}
                  </span>
                  <span
                    style={{
                      color: a.decision.startsWith("deny") ? "var(--led-error)" : "var(--led-online)",
                    }}
                  >
                    {a.decision}
                  </span>
                </div>
              ))
            )}
          </div>
        </section>
      </div>
    </div>
  );
}
