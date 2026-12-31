import { ArrowDownLeft, ArrowUpRight, FolderOpen, X } from "lucide-react";
import type { TransferRowView } from "../types";
import { formatBytes, formatClock, formatEta, formatSpeed } from "../lib/format";
import { useI18n } from "../i18n";

interface TransferRowProps {
  row: TransferRowView;
  onOpen: (path: string) => void;
  onCancel?: (id: string) => void;
}

export function TransferRow({ row, onOpen, onCancel }: TransferRowProps) {
  const { t } = useI18n();
  const isActive = row.status === "in_progress" || row.status === "cancelling";
  const pct =
    row.status === "completed"
      ? 100
      : row.bytes_total !== null && row.bytes_total > 0
        ? Math.min(100, (row.bytes_done / row.bytes_total) * 100)
        : row.bytes_total === 0
          ? 0
          : isActive
            ? 35
            : 0;

  const barColor =
    row.status === "failed" || row.status === "cancelled" || row.status === "cancelling"
      ? "var(--led-error)"
      : row.source === "mcp"
        ? "var(--led-mcp)"
        : "var(--accent)";

  const ok = row.status === "completed";
  const statusLabel =
    row.status === "completed"
      ? t("transfer.delivered")
      : row.status === "cancelling"
        ? t("transfer.cancelling")
        : row.status === "cancelled"
          ? t("transfer.cancelled")
          : row.status === "failed"
            ? t("transfer.failed")
            : null;

  return (
    <div className="relative overflow-hidden rounded-[12px] border border-[var(--border)] bg-[var(--bg-surface)] px-3.5 py-2.5">
      {isActive && (
        <div
          className="pointer-events-none absolute inset-y-0 left-0 transition-[width] duration-200 ease-out"
          style={{ width: `${pct}%`, background: "var(--bg-progress)" }}
        />
      )}

      <div className="relative flex items-center justify-between gap-2.5">
        <div className="flex min-w-0 items-center gap-2.5">
          <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-[8px] bg-[var(--bg-canvas)] text-[var(--ink-secondary)]">
            {row.direction === "send" ? (
              <ArrowUpRight size={14} strokeWidth={1.6} />
            ) : (
              <ArrowDownLeft size={14} strokeWidth={1.6} />
            )}
          </div>
          <div className="min-w-0">
            <div className="flex items-center gap-1.5">
              {row.source === "mcp" && (
                <span className="mono text-[9.5px] font-semibold" style={{ color: "var(--led-mcp)" }}>
                  [MCP]
                </span>
              )}
              <span className="truncate text-[13px] font-medium text-[var(--ink-primary)]">
                {row.file_name}
              </span>
              {row.destination === "agent_inbox" && (
                <span className="mono shrink-0 rounded-[4px] border border-[var(--border)] bg-[var(--bg-canvas)] px-1 text-[9.5px] text-[var(--ink-secondary)]">
                  inbox
                </span>
              )}
            </div>
            <div className="mono flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5 text-[10.5px] text-[var(--ink-tertiary)]">
              <span className="truncate">{row.peer_alias}</span>
              <span>·</span>
              <span>
                {row.bytes_total !== null
                  ? `${formatBytes(row.bytes_done)} / ${formatBytes(row.bytes_total)}`
                  : formatBytes(row.bytes_done)}
              </span>
              {isActive ? (
                <>
                  <span>·</span>
                  <span className="text-[var(--ink-secondary)]">{formatSpeed(row.speed_bps)}</span>
                  <span>{formatEta(row.eta_secs)}</span>
                </>
              ) : (
                <>
                  <span>·</span>
                  <span>{formatClock(row.created_at_unix)}</span>
                </>
              )}
            </div>
            {row.error && !isActive && (
              <div
                data-selectable
                className="mono mt-0.5 break-words text-[10px]"
                style={{ color: "var(--led-error)" }}
              >
                {row.error}
              </div>
            )}
          </div>
        </div>

        <div className="flex shrink-0 items-center gap-1.5">
          {row.status === "in_progress" && onCancel && row.direction === "send" && (
            <button
              title={t("transfer.cancelTitle")}
              aria-label={t("transfer.cancelTitle")}
              onClick={() => onCancel(row.id)}
              className="rounded-[7px] p-1 text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
            >
              <X size={13} strokeWidth={1.6} />
            </button>
          )}
          {statusLabel && (
            <span
              className="mono rounded-[6px] px-2 py-0.5 text-[10px] font-medium"
              style={{
                background: ok ? "var(--led-online-soft)" : "var(--led-error-soft)",
                color: ok ? "var(--led-online)" : "var(--led-error)",
              }}
            >
              {statusLabel}
            </span>
          )}
          {row.final_path && ok && (
            <button
              title={t("transfer.openFileTitle")}
              aria-label={t("transfer.openFileTitle")}
              onClick={() => onOpen(row.final_path!)}
              className="rounded-[7px] p-1 text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
            >
              <FolderOpen size={13} strokeWidth={1.6} />
            </button>
          )}
        </div>
      </div>

      {isActive && (
        <div
          className="absolute bottom-0 left-0 h-[2px] transition-[width] duration-200 ease-out"
          style={{ width: `${pct}%`, background: barColor }}
        />
      )}
    </div>
  );
}
