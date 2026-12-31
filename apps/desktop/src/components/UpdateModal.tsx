import { ArrowUpRight, Smartphone, Sparkles, X } from "lucide-react";
import type { UpdateInfo } from "../types";
import { useI18n } from "../i18n";

interface UpdateModalProps {
  update: UpdateInfo;
  currentVersion: string;
  onUpdateNow: () => void;
  onSnooze: () => void;
  onIgnore: () => void;
  onShareAndroid: () => void;
}

export function UpdateModal({
  update,
  currentVersion,
  onUpdateNow,
  onSnooze,
  onIgnore,
  onShareAndroid,
}: UpdateModalProps) {
  const { t } = useI18n();

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={t("update.title")}
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onSnooze();
      }}
      className="pl-backdrop-enter fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4"
    >
      <div className="pl-modal-enter w-full max-w-[372px] overflow-hidden rounded-[12px] border border-[var(--border-strong)] bg-[var(--bg-surface)] p-4">
        <div className="flex items-start justify-between gap-2">
          <div className="flex items-center gap-2 text-[var(--ink-primary)]">
            <Sparkles size={15} strokeWidth={1.7} />
            <span className="text-[13px] font-semibold">{t("update.title")}</span>
            <span
              className="mono rounded-[5px] px-1.5 py-0.5 text-[10px] font-medium"
              style={{
                background: "var(--led-online-soft)",
                color: "var(--led-online)",
              }}
            >
              {update.tag_name}
            </span>
          </div>
          <button
            aria-label={t("common.close")}
            onClick={onSnooze}
            className="pl-press flex h-6 w-6 items-center justify-center rounded-[6px] text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
          >
            <X size={14} strokeWidth={1.7} />
          </button>
        </div>

        <p className="mt-2 text-[12px] leading-relaxed text-[var(--ink-secondary)]">
          {t("update.subtitle", { tag: update.tag_name, current: currentVersion })}
        </p>

        <div className="mono mt-3 max-h-[120px] overflow-y-auto whitespace-pre-wrap rounded-[8px] border border-[var(--border)] bg-[var(--bg-canvas)] p-2.5 text-[10.5px] leading-relaxed text-[var(--ink-secondary)]">
          {update.notes_preview.trim() ? update.notes_preview : t("update.noNotes")}
        </div>

        {update.has_apk_asset && (
          <button
            onClick={onShareAndroid}
            className="pl-press mt-2.5 flex w-full items-center justify-center gap-1.5 rounded-[8px] border border-[var(--border)] bg-[var(--bg-canvas)] py-1.5 text-[11.5px] font-medium text-[var(--ink-primary)] hover:border-[var(--border-strong)] hover:bg-[var(--bg-tint)]"
          >
            <Smartphone size={13} strokeWidth={1.6} />
            {t("update.getAndroid")}
          </button>
        )}

        <div className="mt-3.5 flex items-center justify-between gap-2">
          <button
            onClick={onIgnore}
            className="pl-press rounded-[7px] px-2 py-1 text-[11.5px] text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
          >
            {t("update.ignore")}
          </button>
          <div className="flex items-center gap-1.5">
            <button
              onClick={onSnooze}
              className="pl-press rounded-[8px] border border-[var(--border)] bg-[var(--bg-surface)] px-3 py-1.5 text-[12px] text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
            >
              {t("update.later")}
            </button>
            <button
              autoFocus
              onClick={onUpdateNow}
              className="pl-press flex items-center gap-1 rounded-[8px] px-3 py-1.5 text-[12px] font-medium"
              style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
            >
              {t("update.now")}
              <ArrowUpRight size={13} strokeWidth={1.8} />
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
