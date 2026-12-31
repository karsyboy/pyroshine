import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { RestorePlan } from "../api/types";
import { RestoreSummary } from "./Maintenance";

const plan: RestorePlan = {
  created_at_ms: 0,
  server: "0.27.0",
  revision: "r",
  changed_paths: ["name", "stream.port"],
  clients: ["TV"],
  profiles: ["Alex"],
  emptied_profiles: [],
  reassigned_clients: [],
  unknown_clients: 1,
  applications: 1,
};

describe("restore summary", () => {
  it("names everything that changes", () => {
    const html = renderToStaticMarkup(<RestoreSummary plan={plan} />);
    for (const text of ["2 settings change", "stream.port", "change for: TV", "profiles are added or change: Alex", "One application is", "One device in the backup is not paired"]) {
      expect(html).toContain(text);
    }
  });

  it("warns of files that go and of devices that get to something else", () => {
    expect(renderToStaticMarkup(<RestoreSummary plan={plan} />)).not.toContain("MuiAlert");
    const html = renderToStaticMarkup(<RestoreSummary plan={{ ...plan, emptied_profiles: ["Guest"], reassigned_clients: ["Tablet"] }} />);
    expect(html).toContain("empty themselves after each use again: Guest");
    expect(html).toContain("these devices may use changes: Tablet");
  });

  it("says when nothing changes", () => {
    const html = renderToStaticMarkup(<RestoreSummary plan={{ ...plan, changed_paths: [], clients: [], profiles: [], applications: 0, unknown_clients: 0 }} />);
    expect(html).toContain("already has these settings");
  });
});
