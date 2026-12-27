import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import fixtureJson from "../api/consoles.fixture.json";
import type { ConsolesSnapshot, PairedClient } from "../api/types";
import { ClientSettingsPanel, ClientsPage, PermissionsPanel } from "./Clients";

const daemon = vi.hoisted(() => ({
  notify: () => {},
  clients: null as { clients: PairedClient[]; legacy_client_ids: string[] } | null,
  consoles: null as ConsolesSnapshot | null,
}));
vi.mock("../state/daemon", () => ({ useDaemon: () => daemon, useNow: () => 0 }));

const client: PairedClient = {
  fingerprint: "ab".repeat(32),
  client_ids: ["moonlight"],
  label: "Tablet",
  paired_at_ms: null,
  last_seen_ms: null,
  last_address: null,
  permissions: { launch: true, other_sessions: false, keyboard: true, pointer: true, controllers: true, microphone: false, power: false, approve_devices: false, commands: false, clipboard: false },
  settings: { max_bitrate_kbps: 20000, adaptive_bitrate: null, frame_limit: { fps: 90 }, night_mode: true, headphone_surround: false, console: "alex", console_choices: [], console_only: false },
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

describe("client stream settings", () => {
  it("shows what differs from the PC's settings", () => {
    const html = renderToStaticMarkup(<ClientSettingsPanel client={client} />);
    const values = [...html.matchAll(/<input[^>]*value="([^"]*)"/g)].map((match) => match[1]);
    expect(values).toEqual(["20", "default", "on", "off", "fps", "90", "alex"]);
  });

  it("asks for a frame rate only with a fixed limit", () => {
    const html = renderToStaticMarkup(<ClientSettingsPanel client={{ ...client, settings: { ...client.settings, frame_limit: "stream" } }} />);
    expect(html).not.toContain("Frames per second");
  });
});

describe("a client's console", () => {
  const page = (console: string | null, opened: string | null = null) => {
    daemon.clients = { clients: [{ ...client, settings: { ...client.settings, console } }], legacy_client_ids: [] };
    daemon.consoles = console === null ? null : (fixtureJson as ConsolesSnapshot);
    return renderToStaticMarkup(<ClientsPage request={null} opened={opened} />);
  };

  it("is named in the list, and not mentioned without one", () => {
    expect(page("alex")).toContain("Plays in Alex");
    expect(page(null)).not.toContain("Plays in");
    expect(page(null).toLowerCase()).not.toContain("console");
  });

  it("opens with a link to the client", () => {
    expect(page("alex")).not.toContain("Highest bitrate");
    expect(page("alex", client.fingerprint)).toContain("Highest bitrate");
  });
});
