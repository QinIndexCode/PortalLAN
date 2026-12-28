import { createContext, useCallback, useContext, useEffect, useMemo, useState } from "react";
import { emit, listen } from "@tauri-apps/api/event";
import { en, type TranslationDict, type TranslationKey } from "./locales/en";
import { zhCN } from "./locales/zh-CN";

export interface LocaleDefinition {
  code: string;
  nativeName: string;
  messages: TranslationDict;
}

/**
 * Single registry for desktop UI languages.
 * To add a new language:
 * 1. Create `src/i18n/locales/<code>.ts` exporting an object typed `TranslationDict`.
 * 2. Append one entry below.
 */
export const LOCALE_REGISTRY: readonly LocaleDefinition[] = [
  { code: "en", nativeName: "English", messages: en },
  { code: "zh-CN", nativeName: "简体中文", messages: zhCN },
];

export type LocaleCode = (typeof LOCALE_REGISTRY)[number]["code"];

const STORAGE_KEY = "portallan.locale";

function normalizeLocale(raw: string | null | undefined): string {
  if (!raw) return "en";
  const exact = LOCALE_REGISTRY.find((l) => l.code.toLowerCase() === raw.toLowerCase());
  if (exact) return exact.code;
  const prefix = raw.toLowerCase().split("-")[0];
  const partial = LOCALE_REGISTRY.find((l) => l.code.toLowerCase().startsWith(prefix));
  return partial ? partial.code : "en";
}

function detectInitialLocale(): string {
  try {
    const saved = window.localStorage.getItem(STORAGE_KEY);
    if (saved) return normalizeLocale(saved);
  } catch {
    // ignore storage access issues
  }
  return normalizeLocale(window.navigator.language);
}

function interpolate(template: string, vars?: Record<string, string | number>): string {
  if (!vars) return template;
  return template.replace(/\{(\w+)\}/g, (_, k: string) =>
    Object.prototype.hasOwnProperty.call(vars, k) ? String(vars[k]) : `{${k}}`
  );
}

export interface I18nContextValue {
  locale: string;
  setLocale: (code: string) => void;
  supportedLocales: readonly LocaleDefinition[];
  t: (key: TranslationKey, vars?: Record<string, string | number>) => string;
}

const I18nContext = createContext<I18nContextValue | null>(null);

export function I18nProvider({ children }: { children: React.ReactNode }) {
  const [locale, setLocaleState] = useState<string>(detectInitialLocale);

  useEffect(() => {
    document.documentElement.lang = locale;
  }, [locale]);

  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key === STORAGE_KEY && e.newValue) {
        setLocaleState(normalizeLocale(e.newValue));
      }
    };
    window.addEventListener("storage", onStorage);

    let unlisten: (() => void) | undefined;
    listen<string>("locale-changed", (ev) => {
      if (ev.payload) {
        setLocaleState(normalizeLocale(ev.payload));
      }
    })
      .then((fn) => {
        unlisten = fn;
      })
      .catch(() => {});

    return () => {
      window.removeEventListener("storage", onStorage);
      if (unlisten) unlisten();
    };
  }, []);

  const setLocale = useCallback((code: string) => {
    const next = normalizeLocale(code);
    setLocaleState(next);
    try {
      window.localStorage.setItem(STORAGE_KEY, next);
    } catch {
      // ignore
    }
    emit("locale-changed", next).catch(() => {});
  }, []);

  const t = useCallback(
    (key: TranslationKey, vars?: Record<string, string | number>) => {
      const def = LOCALE_REGISTRY.find((l) => l.code === locale);
      const raw = def?.messages[key] ?? en[key] ?? key;
      return interpolate(raw, vars);
    },
    [locale]
  );

  const value = useMemo<I18nContextValue>(
    () => ({ locale, setLocale, supportedLocales: LOCALE_REGISTRY, t }),
    [locale, setLocale, t]
  );

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
}

export function useI18n(): I18nContextValue {
  const ctx = useContext(I18nContext);
  if (!ctx) {
    throw new Error("useI18n must be used inside <I18nProvider>");
  }
  return ctx;
}
