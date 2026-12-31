import { useEffect, useRef, useState } from "react";
import { ShieldCheck } from "lucide-react";
import type { SasConfirmPayload } from "../types";
import { useI18n } from "../i18n";

interface SasConfirmModalProps {
  request: SasConfirmPayload;
  receivedAtMs?: number;
  onRespond: (allow: boolean) => void;
}

export function SasConfirmModal({ request, receivedAtMs, onRespond }: SasConfirmModalProps) {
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
      aria-label={t("sas.title")}
      className="pl-backdrop-enter fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4"
    >
      <div className="pl-modal-enter w-full max-w-[360px] rounded-[12px] border border-[var(--border-strong)] bg-[var(--bg-surface)] p-4">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2 text-[var(--accent)]">
            <ShieldCheck size={16} strokeWidth={1.7} />
            <span className="text-[12.5px] font-semibold">{t("sas.title")}</span>
          </div>
          <span className="mono text-[11px] text-[var(--ink-tertiary)]">
            00:{String(remaining).padStart(2, "0")}
          </span>
        </div>

        <p className="mt-2 text-[12px] text-[var(--ink-secondary)]">
          {t("sas.bodyPrefix")}
          <span className="font-medium text-[var(--ink-primary)]">{request.peer_label}</span>
          {t("sas.bodySuffix")}
        </p>

        <div className="mono mt-3 rounded-[8px] border border-[var(--border)] bg-[var(--bg-canvas)] py-3 text-center text-[24px] font-semibold tracking-[0.22em] text-[var(--ink-primary)]">
          {request.sas_code}
        </div>

        <div className="mt-3.5 flex justify-end gap-2">
          <button
            autoFocus
            onClick={() => reply(false)}
            className="rounded-[8px] border border-[var(--border)] bg-[var(--bg-surface)] px-3 py-1.5 text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
          >
            {t("sas.mismatch")}
          </button>
          <button
            onClick={() => reply(true)}
            className="rounded-[8px] px-3 py-1.5 text-[12px] font-medium"
            style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
          >
            {t("sas.match")}
          </button>
        </div>

        <div className="mt-3 h-[2px] w-full overflow-hidden rounded-full bg-[var(--bg-tint)]">
          <div
            className="h-full transition-[width] duration-250 linear"
            style={{
              width: `${(remaining / Math.max(1, request.timeout_secs)) * 100}%`,
              background: "var(--accent)",
            }}
          />
        </div>
      </div>
    </div>
  );
}
