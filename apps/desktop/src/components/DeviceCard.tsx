import { useEffect, useRef, useState } from "react";
import {
  Clipboard,
  Monitor,
  Smartphone,
  Bot,
  Unlink,
  RefreshCw,
  MoreVertical,
  Send,
  FolderUp,
  Inbox,
  Gamepad2,
} from "lucide-react";
import type { PairedDeviceView } from "../types";
import { formatShortRelTime } from "../lib/format";
import { useI18n } from "../i18n";

interface DeviceCardProps {
  device: PairedDeviceView;
  dragHover: boolean;
  onDragEnter: () => void;
  onDragLeave: () => void;
  onDropFiles: (files: FileList) => void;
  onPickFiles: () => void;
  onPickFolder: () => void;
  onPickForInbox: () => void;
  onSendClipboard: () => void;
  onToggleAgent: () => void;
  onToggleRemote: () => void;
  onReconnect: () => void;
  onRevoke: () => void;
}

export function DeviceCard({
  device,
  dragHover,
  onDragEnter,
  onDragLeave,
  onDropFiles,
  onPickFiles,
  onPickFolder,
  onPickForInbox,
  onSendClipboard,
  onToggleAgent,
  onToggleRemote,
  onReconnect,
  onRevoke,
}: DeviceCardProps) {
  const { t } = useI18n();
  const [menuOpen, setMenuOpen] = useState(false);
  const [confirmUnpair, setConfirmUnpair] = useState(false);
  const menuWrapRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!menuOpen) {
      setConfirmUnpair(false);
      return;
    }
    const onDown = (e: MouseEvent) => {
      if (menuWrapRef.current && !menuWrapRef.current.contains(e.target as Node)) {
        setMenuOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setMenuOpen(false);
      }
    };
    document.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey);
    };
  }, [menuOpen]);

  const ledColor = device.mcp_active
    ? "var(--led-mcp)"
    : device.online
      ? "var(--led-online)"
      : "var(--led-offline)";

  return (
    <div
      data-device-id={device.device_id}
      onDragOver={(e) => {
        e.preventDefault();
        onDragEnter();
      }}
      onDragLeave={onDragLeave}
      onDrop={(e) => {
        e.preventDefault();
        onDragLeave();
        if (e.dataTransfer?.files?.length) {
          onDropFiles(e.dataTransfer.files);
        }
      }}
      className="relative rounded-[12px] border px-3.5 py-3 transition-colors"
      style={{
        background: dragHover ? "var(--bg-progress)" : "var(--bg-surface)",
        borderColor: dragHover ? "var(--ink-primary)" : "var(--border)",
      }}
    >
      <div className="flex items-center justify-between gap-2.5">
        <div className="flex min-w-0 items-center gap-3">
          <div className="relative h-9 w-9 shrink-0">
            <div className="flex h-full w-full items-center justify-center rounded-[9px] border border-[var(--border)] bg-[var(--bg-canvas)] text-[var(--ink-secondary)]">
              {device.device_kind === "android" ? (
                <Smartphone size={17} strokeWidth={1.6} />
              ) : (
                <Monitor size={17} strokeWidth={1.6} />
              )}
            </div>
            <span
              className="absolute -bottom-0.5 -right-0.5 h-2.5 w-2.5 rounded-full border-2"
              style={{
                background: ledColor,
                borderColor: "var(--bg-surface)",
              }}
            />
          </div>

          <div className="min-w-0">
            <div className="flex items-center gap-1.5">
              <span className="truncate text-[13.5px] font-semibold tracking-[-0.01em] text-[var(--ink-primary)]">
                {device.alias}
              </span>
              {device.agent_send_allowed && (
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
              {device.online && device.remote_session_active && (
                <span
                  className="mono rounded-[4px] px-1 text-[9.5px] font-semibold leading-4"
                  style={{
                    color: "var(--led-error)",
                    background: "var(--bg-tint)",
                  }}
                >
                  {t("device.remoteBadge")}
                </span>
              )}
            </div>
            <div className="mono flex items-center gap-1.5 text-[10.5px] text-[var(--ink-tertiary)]">
              <span>{device.short_fingerprint}</span>
              <span>·</span>
              <span style={{ color: device.online ? "var(--led-online)" : "var(--ink-tertiary)" }}>
                {device.online
                  ? t("common.online")
                  : formatShortRelTime(device.last_seen_unix, t("common.justNow"))}
              </span>
              {device.online &&
                (device.effective_speed_bps || device.speed_limit_source === "auto") && (
                  <>
                    <span>·</span>
                    <span className="rounded-[4px] bg-[var(--bg-tint)] px-1 text-[9.5px] text-[var(--ink-secondary)]">
                      {(() => {
                        const rate = device.effective_speed_bps
                          ? `${Math.max(1, Math.round(device.effective_speed_bps / 1_000_000))} MB/s`
                          : "";
                        if (device.speed_limit_source === "peer" && rate) {
                          return t("device.speedCapPeer", { rate });
                        }
                        if (device.speed_limit_source === "local" && rate) {
                          return t("device.speedCapLocal", { rate });
                        }
                        if (device.speed_limit_source === "both" && rate) {
                          return t("device.speedCapBoth", { rate });
                        }
                        if (device.speed_limit_source === "auto") {
                          return rate
                            ? t("device.speedCapAutoVal", { rate })
                            : t("device.speedCapAuto");
                        }
                        return rate;
                      })()}
                    </span>
                  </>
                )}
            </div>
          </div>
        </div>

        <div ref={menuWrapRef} className="relative flex shrink-0 items-center gap-1">
          <button
            onClick={onPickFiles}
            title={t("device.sendFilesTitle")}
            aria-label={t("device.sendFilesTitle")}
            className="pl-press flex items-center gap-1 rounded-[7px] border border-[var(--border-strong)] bg-[var(--bg-canvas)] px-2.5 py-1 text-[11.5px] font-medium text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
          >
            <Send size={12} strokeWidth={1.7} />
            {t("device.sendFiles")}
          </button>
          <button
            onClick={onSendClipboard}
            disabled={!device.online}
            title={t("device.sendClipboardTitle")}
            aria-label={t("device.sendClipboardTitle")}
            className="flex h-7 w-7 items-center justify-center rounded-[7px] border border-[var(--border)] bg-[var(--bg-canvas)] text-[var(--ink-secondary)] transition-colors hover:border-[var(--border-strong)] hover:text-[var(--ink-primary)] disabled:opacity-40"
          >
            <Clipboard size={13} strokeWidth={1.6} />
          </button>
          <button
            onClick={() => setMenuOpen((v) => !v)}
            className="rounded-[7px] p-1.5 text-[var(--ink-secondary)] hover:bg-[var(--bg-tint)]"
            title={t("device.moreActions")}
            aria-label={t("device.moreActions")}
            aria-expanded={menuOpen}
          >
            <MoreVertical size={15} strokeWidth={1.6} />
          </button>

          {menuOpen && (
            <div
              role="menu"
              className="pl-menu-enter absolute right-0 top-9 z-30 min-w-[164px] overflow-hidden rounded-[10px] border border-[var(--border-strong)] bg-[var(--bg-surface)] py-1"
            >
              <button
                onClick={() => {
                  setMenuOpen(false);
                  onPickFolder();
                }}
                className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
              >
                <FolderUp size={13} strokeWidth={1.6} />
                {t("device.sendFolder")}
              </button>
              {device.agent_send_allowed && device.device_kind !== "android" && (
                <button
                  onClick={() => {
                    setMenuOpen(false);
                    onPickForInbox();
                  }}
                  className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
                >
                  <Inbox size={13} strokeWidth={1.6} style={{ color: "var(--led-mcp)" }} />
                  {t("device.sendToInbox")}
                </button>
              )}
              {!device.online && (
                <button
                  onClick={() => {
                    setMenuOpen(false);
                    onReconnect();
                  }}
                  className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
                >
                  <RefreshCw size={13} strokeWidth={1.6} />
                  {t("device.reconnectLast")}
                </button>
              )}
              <button
                onClick={() => {
                  setMenuOpen(false);
                  onSendClipboard();
                }}
                disabled={!device.online}
                className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)] disabled:opacity-40"
              >
                <Clipboard size={13} strokeWidth={1.6} />
                {t("device.sendClipboard")}
              </button>
              <button
                onClick={() => {
                  setMenuOpen(false);
                  onToggleAgent();
                }}
                className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
              >
                <Bot size={13} strokeWidth={1.6} style={{ color: "var(--led-mcp)" }} />
                {device.agent_send_allowed ? t("device.denyAgent") : t("device.allowAgent")}
              </button>
              <button
                onClick={() => {
                  setMenuOpen(false);
                  onToggleRemote();
                }}
                className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
              >
                <Gamepad2 size={13} strokeWidth={1.6} />
                {device.remote_control_allowed ? t("device.denyRemote") : t("device.allowRemote")}
              </button>
              <div className="my-1 border-t border-[var(--border)]" />
              <button
                onClick={() => {
                  if (!confirmUnpair) {
                    setConfirmUnpair(true);
                    return;
                  }
                  setConfirmUnpair(false);
                  setMenuOpen(false);
                  onRevoke();
                }}
                className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[12px] font-medium hover:bg-[var(--bg-tint)]"
                style={{ color: "var(--led-error)" }}
              >
                <Unlink size={13} strokeWidth={1.6} />
                {confirmUnpair ? t("device.confirmUnpair") : t("device.unpair")}
              </button>
            </div>
          )}
        </div>
      </div>

      {dragHover && (
        <div className="mono mt-2 border-t border-[var(--ink-primary)] pt-1.5 text-[11px] text-[var(--ink-primary)]">
          {t("device.dropRelease", { alias: device.alias })}
        </div>
      )}
    </div>
  );
}
