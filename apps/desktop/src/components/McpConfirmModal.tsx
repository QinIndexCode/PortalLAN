import { useEffect, useRef, useState } from "react";
import { ShieldAlert } from "lucide-react";
import type { McpConfirmPayload } from "../types";
import { formatBytes } from "../lib/format";
import { useI18n } from "../i18n";

interface McpConfirmModalProps {
  request: McpConfirmPayload;
  receivedAtMs?: number;
  onRespond: (allow: boolean) => void;
}

export function McpConfirmModal({ request, receivedAtMs, onRespond }: McpConfirmModalProps) {
  const { t } = useI18n();
  const [remaining, setRemaining] = useState(request.timeout_secs);
  const onRespondRef = useRef(onRespond);
  const respondedRef = useRef(false);
  onRespondRef.current = onRespond;

  const reply = (allow: boolean) => {
    if (respondedRef.current) return;
    respondedRef.current = true;
    onRespondRef.current(allow);
  };

  useEffect(() => {
    respondedRef.current = false;
    const deadline = (receivedAtMs ?? Date.now()) + request.timeout_secs * 1000;
    const tick = () => {
      const rem = Math.max(0, Math.ceil((deadline - Date.now()) / 1000));
      setRemaining(rem);
      if (rem <= 0) {
        window.clearInterval(timer);
        if (!respondedRef.current) {
          respondedRef.current = true;
          onRespondRef.current(false);
        }
      }
    };
    const timer = window.setInterval(tick, 250);
    tick();
    return () => {
      window.clearInterval(timer);
    };
  }, [request.request_id, request.timeout_secs, receivedAtMs]);

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={t("mcp.title")}
      className="pl-backdrop-enter fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4"
    >
      <div className="pl-modal-enter w-full max-w-[372px] rounded-[12px] border border-[var(--border-strong)] bg-[var(--bg-surface)] p-4">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2 text-[var(--led-mcp)]">
            <ShieldAlert size={16} strokeWidth={1.7} />
            <span className="mono text-[12px] font-semibold">{t("mcp.title")}</span>
          </div>
          <span className="mono text-[11px] text-[var(--ink-tertiary)]">
            00:{String(remaining).padStart(2, "0")}
          </span>
        </div>

        <p className="mt-2 text-[12px] text-[var(--ink-secondary)]">
          {t("mcp.bodyPrefix")}
          <span className="font-medium text-[var(--ink-primary)]">{request.target_alias}</span>
          {request.destination === "agent_inbox" ? " (agent-inbox)" : ""}
        </p>

        <div className="mt-3 rounded-[8px] border border-[var(--border)] bg-[var(--bg-canvas)] p-2.5">
          <div className="mono break-all text-[11px] text-[var(--ink-primary)]">
            {request.canonical_path}
          </div>
          <div className="mono mt-1 text-[10.5px] text-[var(--ink-tertiary)]">
            {t("mcp.size", { size: formatBytes(request.size_bytes) })}
          </div>
        </div>

        <div className="mt-3.5 flex justify-end gap-2">
          <button
            autoFocus
            onClick={() => reply(false)}
            className="rounded-[8px] border border-[var(--border)] bg-[var(--bg-surface)] px-3 py-1.5 text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
          >
            {t("mcp.deny")}
          </button>
          <button
            onClick={() => reply(true)}
            className="rounded-[8px] px-3 py-1.5 text-[12px] font-medium"
            style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
          >
            {t("mcp.allowOnce")}
          </button>
        </div>

        <div className="mt-3 h-[2px] w-full overflow-hidden rounded-full bg-[var(--bg-tint)]">
          <div
            className="h-full transition-[width] duration-250 linear"
            style={{
              width: `${(remaining / Math.max(1, request.timeout_secs)) * 100}%`,
              background: "var(--led-mcp)",
            }}
          />
        </div>
      </div>
    </div>
  );
}
