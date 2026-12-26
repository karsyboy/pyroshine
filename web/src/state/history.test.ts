import { describe, expect, it } from "vitest";
import type { HistoryEntry, HistoryPage } from "../api/types";
import { withEnded, withOlder } from "./history";

const session = (id: number, started = id * 1000, ended: number | null = started + 500): HistoryEntry => ({
  id,
  epoch: id,
  application: "Game",
  started_at_ms: started,
  ended_at_ms: ended,
  disconnects: 0,
  reconnects: 0,
  events: [],
});
const page = (entries: HistoryEntry[], total = entries.length, max_sessions = 1000): HistoryPage => ({
  available: true,
  retention_days: 90,
  max_sessions,
  total,
  entries,
});
const ids = (shown: HistoryPage) => shown.entries.map((entry) => entry.id);

describe("a session that ends while the history is open", () => {
  it("replaces its running row and counts once", () => {
    const shown = withEnded(page([session(3, 3000, null), session(2)], 5), session(3));
    expect(shown.entries).toEqual([session(3), session(2)]);
    expect(shown.total).toBe(5);
    expect(withEnded(shown, session(3))).toEqual(shown);
  });

  it("is added in list order when it started after the page was read", () => {
    const shown = withEnded(page([session(2), session(1)], 5), session(3));
    expect(ids(shown)).toEqual([3, 2, 1]);
    expect(shown.total).toBe(6);
    // The clock went back before it started.
    expect(ids(withEnded(page([session(2), session(1)]), session(3, 1500)))).toEqual([2, 3, 1]);
    expect(ids(withEnded(page([session(2), session(1)]), session(3, 500)))).toEqual([2, 1, 3]);
    expect(ids(withEnded(page([]), session(3)))).toEqual([3]);
  });

  it("waits for the older sessions when it belongs to them", () => {
    const shown = page([session(2), session(1)], 5);
    expect(withEnded(shown, session(3, 500))).toBe(shown);
  });

  it("takes the place of the oldest session of a full history", () => {
    const shown = withEnded(page([session(2), session(1)], 2, 2), session(3));
    expect(ids(shown)).toEqual([3, 2]);
    expect(shown.total).toBe(2);
  });
});

describe("older sessions", () => {
  it("follow the page without repeating a session or undoing its end", () => {
    const shown = withOlder(page([session(4), session(3)], 4), page([session(3, 3000, null), session(2), session(1)], 4));
    expect(shown.entries).toEqual([session(4), session(3), session(2), session(1)]);
    expect(shown.total).toBe(4);
  });

  it("do not count a session that started meanwhile twice", () => {
    const shown = withOlder(page([session(3), session(2)], 3), page([session(1)], 4));
    expect(shown.total).toBe(3);
    expect(withEnded(shown, session(4)).total).toBe(4);
  });

  it("follow a history that got shorter", () => {
    expect(withOlder(page([session(3), session(2)], 5), page([], 2)).total).toBe(2);
  });
});
