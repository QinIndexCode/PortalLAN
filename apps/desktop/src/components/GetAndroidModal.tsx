import { useEffect, useRef, useState } from "react";
import {
  Check,
  ChevronRight,
  Copy,
  Download,
  FolderOpen,
  Loader2,
  RefreshCw,
  Smartphone,
  X,
} from "lucide-react";
import type { TempShareInfo } from "../types";
import { api } from "../lib/api";
import { formatBytes } from "../lib/format";
import { useI18n } from "../i18n";
import { QrBox } from "./QrBox";

interface GetAndroidModalProps {
  onClose: () => void;
}

export function GetAndroidModal({ onClose }: GetAndroidModalProps) {
  const { t } = useI18n();
  const [loadingMode, setLoadingMode] = useState<"official" | "local" | null>(null);
  const [share, setShare] = useState<TempShareInfo | null>(null);
  const [remaining, setRemaining] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [showOtherUrls, setShowOtherUrls] = useState(false);
  const copiedTimerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (copiedTimerRef.current !== null) {
        window.clearTimeout(copiedTimerRef.current);
      }
      api.stopTempApkServer().catch(() => {});
    };
  }, []);

  useEffect(() => {
    if (!share) {
      setRemaining(0);
      return;
    }
    const tick = () => {
      const rem = Math.max(0, share.expires_at_unix - Math.floor(Date.now() / 1000));
      setRemaining(rem);
    };
    tick();
    const id = window.setInterval(tick, 500);
    return () => window.clearInterval(id);
  }, [share]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onClose]);

  const startOfficial = async () => {
    if (loadingMode) return;
    setError(null);
    setLoadingMode("official");
    setShowOtherUrls(false);
    try {
      const info = await api.downloadAndShareLatestApk();
      setShare(info);
    } catch (e) {
      setError(String(e));
    } finally {
      setLoadingMode(null);
    }
  };

  const startLocal = async () => {
    if (loadingMode) return;
    setError(null);
    setLoadingMode("local");
    setShowOtherUrls(false);
    try {
      const info = await api.pickAndShareLocalApk();
      if (info) {
        setShare(info);
      }
    } catch (e) {
      setError(String(e));
    } finally {
      setLoadingMode(null);
    }
  };

  const stopAndClose = () => {
    api.stopTempApkServer().catch(() => {});
    onClose();
  };

  const copyText = async (key: string, value: string) => {
    try {
      await navigator.clipboard.writeText(value);
      if (copiedTimerRef.current !== null) {
        window.clearTimeout(copiedTimerRef.current);
      }
      setCopiedKey(key);
      copiedTimerRef.current = window.setTimeout(() => {
        setCopiedKey((cur) => (cur === key ? null : cur));
        copiedTimerRef.current = null;
      }, 1500);
    } catch (e) {
      setError(String(e));
    }
  };

  const expired = share !== null && remaining <= 0;
  const shortSha =
    share && share.sha256_hex.length >= 14
      ? `${share.sha256_hex.slice(0, 8)}…${share.sha256_hex.slice(-6)}`
      : share?.sha256_hex ?? "";
  const extraUrls = share ? share.candidate_urls.filter((u) => u !== share.page_url) : [];

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={t("androidShare.title")}
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) stopAndClose();
      }}
      className="pl-backdrop-enter fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4"
    >
      <div className="pl-modal-enter w-full max-w-[368px] overflow-hidden rounded-[12px] border border-[var(--border-strong)] bg-[var(--bg-surface)]">
        <div className="flex items-center justify-between border-b border-[var(--border)] px-4 py-3">
          <div className="flex items-center gap-2 text-[var(--ink-primary)]">
            <Smartphone size={15} strokeWidth={1.7} />
            <span className="text-[13px] font-semibold">{t("androidShare.title")}</span>
          </div>
          <button
            aria-label={t("common.close")}
            onClick={stopAndClose}
            className="pl-press flex h-6 w-6 items-center justify-center rounded-[6px] text-[var(--ink-tertiary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
          >
            <X size={14} strokeWidth={1.7} />
          </button>
        </div>

        <div className="p-4">
          {!share ? (
            <div className="space-y-3">
              <p className="text-[12px] leading-relaxed text-[var(--ink-secondary)]">
                {t("androidShare.subtitle")}
              </p>

              {error && (
                <div
                  data-selectable
                  className="pl-panel-enter mono break-words rounded-[8px] border px-2.5 py-2 text-[10.5px]"
                  style={{
                    borderColor: "var(--led-error)",
                    background: "var(--led-error-soft)",
                    color: "var(--led-error)",
                  }}
                >
                  {error}
                </div>
              )}

              <div className="space-y-2 pt-0.5">
                <button
                  disabled={loadingMode !== null}
                  onClick={startOfficial}
                  className="pl-press flex h-10 w-full items-center justify-center gap-2 rounded-[9px] text-[12.5px] font-medium disabled:opacity-65"
                  style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
                >
                  {loadingMode === "official" ? (
                    <>
                      <Loader2 size={14} className="animate-spin" />
                      {t("androidShare.fetching")}
                    </>
                  ) : (
                    <>
                      <Download size={14} strokeWidth={1.8} />
                      {t("androidShare.downloadOfficial")}
                    </>
                  )}
                </button>
                <button
                  disabled={loadingMode !== null}
                  onClick={startLocal}
                  className="pl-press flex h-9 w-full items-center justify-center gap-2 rounded-[9px] border border-[var(--border-strong)] bg-[var(--bg-canvas)] text-[12px] font-medium text-[var(--ink-primary)] hover:bg-[var(--bg-tint)] disabled:opacity-60"
                >
                  {loadingMode === "local" ? (
                    <Loader2 size={14} className="animate-spin" />
                  ) : (
                    <FolderOpen size={14} strokeWidth={1.6} />
                  )}
                  {t("androidShare.pickLocal")}
                </button>
              </div>
            </div>
          ) : (
            <div className="pl-panel-enter space-y-3">
              <div className="flex items-start gap-3">
                <div className={expired ? "opacity-35 transition-opacity" : "transition-opacity"}>
                  <QrBox value={share.page_url} size={114} />
                </div>
                <div className="min-w-0 flex-1 space-y-2">
                  <div className="flex items-center justify-between gap-2">
                    <span className="mono truncate text-[12px] font-semibold text-[var(--ink-primary)]">
                      {share.version}
                    </span>
                    <span
                      className="mono shrink-0 rounded-[5px] px-1.5 py-0.5 text-[10px] font-medium"
                      style={
                        expired
                          ? { background: "var(--led-error-soft)", color: "var(--led-error)" }
                          : { background: "var(--accent-soft)", color: "var(--ink-primary)" }
                      }
                    >
                      {expired
                        ? "00:00"
                        : `${String(Math.floor(remaining / 60)).padStart(2, "0")}:${String(
                            remaining % 60
                          ).padStart(2, "0")}`}
                    </span>
                  </div>
                  <div className="mono flex items-center gap-1.5 text-[10.5px] text-[var(--ink-tertiary)]">
                    <span>{formatBytes(share.size_bytes)}</span>
                    <span>·</span>
                    <span>:{share.port}</span>
                  </div>
                  <div
                    className="inline-flex items-center gap-1.5 rounded-[5px] px-1.5 py-0.5 text-[10px] font-medium"
                    style={
                      share.verified
                        ? { background: "var(--led-online-soft)", color: "var(--led-online)" }
                        : { background: "var(--bg-tint)", color: "var(--ink-secondary)" }
                    }
                  >
                    <span
                      className="led"
                      style={{
                        background: share.verified ? "var(--led-online)" : "var(--ink-tertiary)",
                      }}
                    />
                    {share.verified ? t("androidShare.verifiedBadge") : t("androidShare.localBadge")}
                  </div>
                  <p className="text-[11px] leading-relaxed text-[var(--ink-secondary)]">
                    {expired ? t("androidShare.expired") : t("androidShare.scanHint")}
                  </p>
                </div>
              </div>

              <div className="overflow-hidden rounded-[9px] border border-[var(--border)] bg-[var(--bg-canvas)]">
                <div className="flex items-center justify-between gap-2 px-2.5 py-2">
                  <span data-selectable className="mono min-w-0 truncate text-[10.5px] text-[var(--ink-primary)]">
                    {share.page_url}
                  </span>
                  <button
                    onClick={() => copyText("url", share.page_url)}
                    className="pl-press flex shrink-0 items-center gap-1 rounded-[5px] px-1.5 py-0.5 text-[10.5px] text-[var(--ink-secondary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
                  >
                    {copiedKey === "url" ? <Check size={11} /> : <Copy size={11} />}
                    {copiedKey === "url" ? t("common.copied") : t("common.copy")}
                  </button>
                </div>
                <div className="flex items-center justify-between gap-2 border-t border-[var(--border)] px-2.5 py-1.5">
                  <span className="mono min-w-0 truncate text-[10px] text-[var(--ink-tertiary)]">
                    SHA-256 {shortSha}
                  </span>
                  <button
                    onClick={() => copyText("sha", share.sha256_hex)}
                    className="pl-press flex shrink-0 items-center gap-1 rounded-[5px] px-1.5 py-0.5 text-[10px] text-[var(--ink-secondary)] hover:bg-[var(--bg-tint)] hover:text-[var(--ink-primary)]"
                  >
                    {copiedKey === "sha" ? <Check size={11} /> : <Copy size={11} />}
                    {copiedKey === "sha" ? t("common.copied") : t("common.copy")}
                  </button>
                </div>

                {extraUrls.length > 0 && (
                  <div className="pl-accordion border-t border-[var(--border)]" data-open={String(showOtherUrls)}>
                    <button
                      type="button"
                      aria-expanded={showOtherUrls}
                      onClick={() => setShowOtherUrls((v) => !v)}
                      className="flex w-full items-center justify-between px-2.5 py-1.5 text-[11px] text-[var(--ink-secondary)] transition-colors hover:text-[var(--ink-primary)]"
                    >
                      <span>{t("androidShare.otherAddresses", { count: extraUrls.length })}</span>
                      <span className="pl-accordion-chevron text-[var(--ink-tertiary)]">
                        <ChevronRight size={13} strokeWidth={1.8} />
                      </span>
                    </button>
                    <div className="pl-accordion-panel">
                      <div className="pl-accordion-inner">
                        <div className="pl-accordion-content space-y-1 px-2.5 pb-2">
                          {extraUrls.map((u) => (
                            <div
                              key={u}
                              data-selectable
                              className="mono truncate text-[10px] text-[var(--ink-tertiary)]"
                            >
                              {u}
                            </div>
                          ))}
                        </div>
                      </div>
                    </div>
                  </div>
                )}
              </div>

              <div className="flex justify-end gap-2 pt-0.5">
                {expired && (
                  <button
                    onClick={() => {
                      setShare(null);
                      setError(null);
                    }}
                    className="pl-press flex items-center gap-1 rounded-[8px] border border-[var(--border-strong)] bg-[var(--bg-canvas)] px-3 py-1.5 text-[11.5px] font-medium text-[var(--ink-primary)] hover:bg-[var(--bg-tint)]"
                  >
                    <RefreshCw size={12} strokeWidth={1.7} />
                    {t("androidShare.regenerate")}
                  </button>
                )}
                <button
                  onClick={stopAndClose}
                  className="pl-press rounded-[8px] px-3 py-1.5 text-[11.5px] font-medium"
                  style={{ background: "var(--accent)", color: "var(--accent-ink)" }}
                >
                  {t("androidShare.stopAndClose")}
                </button>
              </div>
            </div>
          )}
        </div>

        {share && (
          <div className="h-[2px] w-full bg-[var(--bg-tint)]">
            <div
              className="h-full transition-[width] duration-500 linear"
              style={{
                width: `${(remaining / Math.max(1, share.ttl_secs)) * 100}%`,
                background: expired ? "var(--led-error)" : "var(--accent)",
              }}
            />
          </div>
        )}
      </div>
    </div>
  );
}
