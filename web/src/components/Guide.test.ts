import { describe, expect, it } from "vitest";
import { parse } from "../state/route";
import { GUIDE_STEPS } from "./Guide";

describe("the guide", () => {
  it("links every step to a page that exists", () => {
    for (const step of GUIDE_STEPS) {
      expect(parse(`#/${step.page}`).page).toBe(step.page);
    }
  });
});
