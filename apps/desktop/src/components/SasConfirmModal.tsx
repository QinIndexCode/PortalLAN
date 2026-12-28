import { useEffect, useState } from "react";
import { ShieldCheck } from "lucide-react";
import type { SasConfirmPayload } from "../types";
import { useI18n } from "../i18n";

interface SasConfirmModalProps {
  request: SasConfirmPayload;
  onRespond: (allow: boolean) => void;
}

export function SasConfirmModal({ request, onRespond }: SasConfirmModalProps) {
  const { t } = useI18n();
  const [remaining, setRemaining] = useState(request.timeout_secs);

  useEffect(() => {
    setRemaining(request.timeout_secs);
    const timer = window.setInterval(() => {
      setRemaining((r) => {
        if (r <= 1) {
          window.clearInterval(timer);
          onRespond(false);
          return 0;
        }
        return r - 1;
      });
    }, 1000);
    return () => window.clearInterval(timer);
  }, [request.request_id, request.timeout_secs, onRespond]);

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4">
      <div className="w-full max-w-[360px] rounded-[12px] border border-[var(--border-strong)] bg-[var(--bg-surface)] p-4">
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
            onClick={() => onRespond(false)}
            className="rounded-[8px] border border-[var(--border)] bg-[var(--bg-surface)] px-3 py-1.5 text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
          >
            {t("sas.mismatch")}
          </button>
          <button
            onClick={() => onRespond(true)}
            className="rounded-[8px] px-3 py-1.5 text-[12px] font-medium"
            style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
          >
            {t("sas.match")}
          </button>
        </div>

        <div className="mt-3 h-[2px] w-full overflow-hidden rounded-full bg-[var(--bg-tint)]">
          <div
            className="h-full transition-[width] duration-1000 linear"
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
