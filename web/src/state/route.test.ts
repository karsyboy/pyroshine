import { describe, expect, it } from "vitest";
import { parse, tabOf, tabs } from "./route";

describe("routes", () => {
  it("opens the pages the tray and notifications link to", () => {
    expect(parse("#/dashboard").page).toBe("dashboard");
    const request = parse("#/clients?request=9f2c4e1ab7d34c0e8a61f0c2b5d9e7a4");
    expect(request.page).toBe("clients");
    expect(request.params.get("request")).toBe("9f2c4e1ab7d34c0e8a61f0c2b5d9e7a4");
  });

  it("opens a client's settings from the page of its profile", () => {
    expect(parse("#/profiles").page).toBe("profiles");
    expect(parse("#/clients?client=abab").params.get("client")).toBe("abab");
  });

  it("opens the pages before 0.20 as tabs of their new page", () => {
    const updates = parse("#/updates");
    expect([updates.page, tabOf(updates.params, tabs.settings)]).toEqual(["settings", "updates"]);
    const session = parse("#/history?session=12");
    expect([session.page, tabOf(session.params, tabs.logs)]).toEqual(["logs", "history"]);
    expect(session.params.get("session")).toBe("12");
    expect(tabOf(parse("#/diagnostics").params, tabs.logs)).toBe("diagnostics");
    expect(tabOf(parse("#/maintenance").params, tabs.settings)).toBe("maintenance");
    expect(tabOf(parse("#/settings").params, tabs.settings)).toBe("configuration");
    expect(tabOf(parse("#/settings?tab=nonsense").params, tabs.settings)).toBe("configuration");
  });

  it("accepts aliases and falls back to the dashboard", () => {
    expect(parse("#/pairing").page).toBe("clients");
    expect(parse("#/applications").page).toBe("library");
    expect(parse("#/history/").page).toBe("logs");
    expect(parse("#/home").page).toBe("dashboard");
    expect(parse("").page).toBe("dashboard");
    expect(parse("#/../../etc/passwd").page).toBe("dashboard");
    expect(parse("#/https://example.com").page).toBe("dashboard");
  });
});
