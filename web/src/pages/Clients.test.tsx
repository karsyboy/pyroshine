import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { PairedClient } from "../api/types";
import { PermissionsPanel } from "./Clients";

vi.mock("../state/daemon", () => ({ useDaemon: () => ({ notify: () => {} }), useNow: () => 0 }));

const client: PairedClient = {
  fingerprint: "ab".repeat(32),
  client_ids: ["moonlight"],
  label: "Tablet",
  paired_at_ms: null,
  last_seen_ms: null,
  last_address: null,
  permissions: { launch: true, other_sessions: false, keyboard: true, pointer: true, controllers: true, microphone: false, power: false, approve_devices: false, commands: false, clipboard: false },
};

describe("client permissions", () => {
  it("shows one switch per permission in its stored state", () => {
    const html = renderToStaticMarkup(<PermissionsPanel client={client} />);
    const switches = html.match(/<input[^>]*type="checkbox"[^>]*>/g) ?? [];
    expect(switches).toHaveLength(Object.keys(client.permissions).length);
    expect(switches.map((input) => input.includes("checked"))).toEqual([true, false, true, true, true, false, false, false, false, false]);
    expect(html).toContain("Use other devices&#x27; sessions");
  });
});
