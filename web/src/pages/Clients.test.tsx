import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import fixtureJson from "../api/consoles.fixture.json";
import type { ConsolesSnapshot, PairedClient } from "../api/types";
import { ClientConsoles, ClientSettingsPanel, ClientsPage, PermissionsPanel } from "./Clients";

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
  settings: { max_bitrate_kbps: 20000, adaptive_bitrate: null, frame_limit: { fps: 90 }, night_mode: true, headphone_surround: false, console: "alex", console_choices: ["alex"], desktop_mode: true },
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
    expect(values).toEqual(["20", "default", "on", "off", "fps", "90"]);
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

  it("is named in the list, and not mentioned on a PC without consoles", () => {
    expect(page("alex")).toContain("Console: Alex");
    expect(page("alex")).toContain('href="#/consoles"');
    expect(page(null).toLowerCase()).not.toContain("console");
  });

  it("is all of them, or the Main console, or none at all", () => {
    const shown = (console_choices: string[], consoles = (fixtureJson as ConsolesSnapshot).consoles) =>
      renderToStaticMarkup(<ClientConsoles client={{ ...client, settings: { ...client.settings, console_choices } }} consoles={consoles} />);
    expect(shown(["sam", "@host", "alex"])).toContain("Consoles: Main console, Alex and Sam");
    expect(shown([])).toContain("Console: Main console");
    expect(shown(["@none"], [])).toContain("No console: it is offered nothing");
    expect(shown([], [])).toBe("");
  });

  it("is not among the device's settings", () => {
    const html = renderToStaticMarkup(<ClientSettingsPanel client={client} />);
    expect(html.toLowerCase()).not.toMatch(/console|desktop mode/);
  });

  it("opens with a link to the client", () => {
    expect(page("alex")).not.toContain("Highest bitrate");
    expect(page("alex", client.fingerprint)).toContain("Highest bitrate");
  });
});
