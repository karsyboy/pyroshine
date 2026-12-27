import { useCallback, useEffect, useState } from "react";

/// The seven pages, after upstream Moonshine's control panel: Settings holds Updates and Maintenance,
/// and Logs holds Diagnostics and the session history, as tabs.
export type Page = "dashboard" | "play" | "clients" | "consoles" | "library" | "settings" | "logs";
const pages: Page[] = ["dashboard", "play", "clients", "consoles", "library", "settings", "logs"];

/// The tabs of the pages that have them; the first is the default.
export const tabs = {
  settings: ["configuration", "updates", "maintenance"],
  logs: ["diagnostics", "history"],
} as const;
export type SettingsTab = (typeof tabs.settings)[number];
export type LogsTab = (typeof tabs.logs)[number];

/// Other names a link may use (the tray, notifications, older bookmarks and the pages before 0.20):
/// the page, and the tab it opens.
const aliases: Record<string, [Page, string?]> = {
  home: ["dashboard"],
  session: ["dashboard"],
  performance: ["dashboard"],
  applications: ["library"],
  pairing: ["clients"],
  history: ["logs", "history"],
  sessions: ["logs", "history"],
  diagnostics: ["logs", "diagnostics"],
  updates: ["settings", "updates"],
  maintenance: ["settings", "maintenance"],
  account: ["settings", "maintenance"],
};

export interface Route {
  page: Page;
  params: URLSearchParams;
}

export function parse(hash: string): Route {
  const [path, query = ""] = hash.replace(/^#\/?/, "").split("?");
  const name = path.replace(/\/+$/, "");
  const params = new URLSearchParams(query);
  if (pages.includes(name as Page)) return { page: name as Page, params };
  const [page, tab] = aliases[name] ?? ["dashboard"];
  if (tab && !params.has("tab")) params.set("tab", tab);
  return { page, params };
}

/// The tab `params` asks for, or the page's first.
export function tabOf<T extends string>(params: URLSearchParams, options: readonly T[]): T {
  const tab = params.get("tab");
  return options.includes(tab as T) ? (tab as T) : options[0];
}

/// Hash routing (`#/clients?request=…`): every page has an address the tray,
/// notifications and bookmarks can open directly, and the server only ever
/// serves one document.
export function useRoute(): [Route, (to: string) => void] {
  const [route, setRoute] = useState(() => parse(window.location.hash));
  const navigate = useCallback((to: string) => {
    window.location.hash = `/${to}`;
  }, []);
  useEffect(() => {
    const changed = () => setRoute(parse(window.location.hash));
    window.addEventListener("hashchange", changed);
    window.addEventListener("popstate", changed);
    return () => {
      window.removeEventListener("hashchange", changed);
      window.removeEventListener("popstate", changed);
    };
  }, []);
  return [route, navigate];
}
