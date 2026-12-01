import { describe, expect, it } from "vitest";
import { parse } from "../state/route";
import { GUIDE_STEPS, guideAtStart, placeCard } from "./Guide";

describe("the guide", () => {
  it("opens pages that exist", () => {
    for (const step of GUIDE_STEPS) {
      expect(parse(`#/${step.page}`).page).toBe(step.page.split("?")[0]);
    }
  });

  it("opens by itself until it is turned off", () => {
    expect(guideAtStart(null)).toBe(true);
    expect(guideAtStart({ getItem: () => null })).toBe(true);
    expect(guideAtStart({ getItem: () => "off" })).toBe(false);
  });

  it("puts the card below the part, else above, else beside it", () => {
    const view = { width: 1000, height: 800 };
    const card = { width: 340, height: 200 };
    expect(placeCard({ top: 100, bottom: 200, left: 50, right: 300 }, card, view)).toEqual({ x: 50, y: 212 });
    expect(placeCard({ top: 500, bottom: 700, left: 50, right: 300 }, card, view)).toEqual({ x: 50, y: 288 });
    expect(placeCard({ top: 20, bottom: 780, left: 50, right: 300 }, card, view)).toEqual({ x: 312, y: 20 });
  });
});
