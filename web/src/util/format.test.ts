import { describe, expect, it } from "vitest";
import { uptime } from "./format";

describe("uptime", () => {
  it("stays coarse, since the label updates once a minute", () => {
    expect(uptime(2_000)).toBe("less than a minute");
    expect(uptime(2 * 60_000 + 30_000)).toBe("2 min");
    expect(uptime(3 * 3_600_000)).toBe("3 h");
    expect(uptime(3 * 3_600_000 + 5 * 60_000)).toBe("3 h 5 min");
    expect(uptime(4 * 86_400_000 + 2 * 3_600_000)).toBe("4 d 2 h");
    expect(uptime(-5)).toBe("less than a minute");
  });
});
