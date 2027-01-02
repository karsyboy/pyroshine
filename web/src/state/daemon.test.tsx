import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { StreamHandlers } from "../api/backend";
import type { Overview, UpdateStatus } from "../api/types";
import { DaemonProvider, useDaemon } from "./daemon";
import { waitingUpdate } from "./updates";

// Without a browser there are no effects, so they run while rendering here.
vi.mock("react", async (original) => ({ ...(await original<typeof import("react")>()), useEffect: (effect: () => void) => void effect() }));
vi.mock("./auth", () => ({ useAuth: () => ({ state: { authenticated: true }, signedOut: () => {} }) }));
const stream = vi.hoisted(() => ({ events: [] as [string, unknown][] }));
vi.mock("../api/client", () => ({
  api: {
    recentEvents: () => new Promise(() => {}),
    stream: ({ event }: StreamHandlers) => {
      for (const [name, payload] of stream.events.splice(0)) event(name as never, payload as never);
    },
  },
}));

const update: UpdateStatus = {
  current_version: "0.27.0",
  automatic: true,
  channel: "stable",
  checking: false,
  last_checked_ms: null,
  last_error: null,
  latest: { version: "0.27.1", prerelease: false, published_at: null, url: "https://example.com/v0.27.1" },
  update_available: true,
  dismissed: false,
  install: { kind: "portable", label: "Portable installation", steps: [] },
};
const overview: Overview = { connected: true, server: null, session: null, pairing: null, clients: null, profiles: null, stats: null, update, true_hdr: null, web: null };

function Reminder() {
  return <>{waitingUpdate(useDaemon())?.latest?.version ?? "nothing"}</>;
}

const render = () =>
  renderToStaticMarkup(
    <DaemonProvider>
      <Reminder />
    </DaemonProvider>,
  );

describe("reminder of an update", () => {
  beforeEach(() => {
    stream.events = [["overview", overview]];
  });

  it("is there from the first overview, for a check that ran while no page was open", () => {
    expect(render()).toBe("0.27.1");
  });

  it("goes when the update is dismissed, on this page or another", () => {
    stream.events.push(["update", { ...update, dismissed: true }]);
    expect(render()).toBe("nothing");
  });

  it("follows a reconnection", () => {
    stream.events.push(["overview", { ...overview, update: { ...update, dismissed: true } }]);
    expect(render()).toBe("nothing");
  });
});
