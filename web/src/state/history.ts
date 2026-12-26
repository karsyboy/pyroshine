import type { HistoryEntry, HistoryPage } from "../api/types";

/// Seconds of statistics kept for Home's live graphs (one point per server statistics window).
export const HISTORY = 120;

/// Whether `a` comes after `b` in the list, which is newest first.
const after = (a: HistoryEntry, b: HistoryEntry) =>
  a.started_at_ms < b.started_at_ms || (a.started_at_ms === b.started_at_ms && a.id < b.id);

/// `page` with a session that just ended: the row that showed it running is replaced, a session that
/// started after the page was read is added in its place.
export function withEnded(page: HistoryPage, ended: HistoryEntry): HistoryPage {
  if (page.entries.some((entry) => entry.id === ended.id)) {
    return { ...page, entries: page.entries.map((entry) => (entry.id === ended.id ? ended : entry)) };
  }
  const next = page.entries.findIndex((entry) => after(entry, ended));
  // Older than every listed session (the clock went back): it comes with the older ones.
  if (next < 0 && page.entries.length < page.total) return page;
  const entries = [...page.entries];
  entries.splice(next < 0 ? entries.length : next, 0, ended);
  // The server keeps only so many.
  return { ...page, total: Math.min(page.total + 1, page.max_sessions), entries: entries.slice(0, page.max_sessions) };
}

/// `page` followed by the `older` sessions read after it.
export function withOlder(page: HistoryPage, older: HistoryPage): HistoryPage {
  const listed = new Set(page.entries.map((entry) => entry.id));
  const entries = [...page.entries, ...older.entries.filter((entry) => !listed.has(entry.id))];
  // A session that started since the page was read is not listed; it counts when it ends.
  return { ...older, total: Math.max(entries.length, Math.min(page.total, older.total)), entries };
}

/// `newest`, the first page read again, followed by the older sessions that `page` already lists.
export function withNewest(page: HistoryPage, newest: HistoryPage): HistoryPage {
  const listed = new Set(page.entries.map((entry) => entry.id));
  // Everything there is, or so much new that sessions would be missing between the two.
  if (newest.entries.length >= newest.total || !newest.entries.some((entry) => listed.has(entry.id))) return newest;
  const last = newest.entries[newest.entries.length - 1];
  const entries = [...newest.entries, ...page.entries.filter((entry) => after(entry, last))];
  return { ...newest, total: Math.max(entries.length, newest.total), entries };
}
