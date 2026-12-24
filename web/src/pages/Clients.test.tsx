import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { PairedClient } from "../api/types";
import { ClientSettingsPanel, PermissionsPanel } from "./Clients";

vi.mock("../state/daemon", () => ({ useDaemon: () => ({ notify: () => {} }), useNow: () => 0 }));

const client: PairedClient = {
  fingerprint: "ab".repeat(32),
  client_ids: ["moonlight"],
  label: "Tablet",
  paired_at_ms: null,
  last_seen_ms: null,
  last_address: null,
  permissions: { launch: true, other_sessions: false, keyboard: true, pointer: true, controllers: true, microphone: false, power: false, approve_devices: false, commands: false, clipboard: false, usb: false, upload_files: false, download_files: true },
  settings: { max_bitrate_kbps: 20000, adaptive_bitrate: null, frame_limit: { fps: 90 }, night_mode: true, headphone_surround: false, steam_profile: "alice" },
};

describe("client permissions", () => {
  it("shows one switch per permission in its stored state", () => {
    const html = renderToStaticMarkup(<PermissionsPanel client={client} />);
    const switches = html.match(/<input[^>]*type="checkbox"[^>]*>/g) ?? [];
    expect(switches).toHaveLength(Object.keys(client.permissions).length);
    expect(switches.map((input) => input.includes("checked"))).toEqual([true, false, true, true, true, false, false, false, false, false, false, false, true]);
    expect(html).toContain("Use other devices&#x27; sessions");
  });
});

describe("client stream settings", () => {
  it("shows the Steam profile of the device", () => {
    const html = renderToStaticMarkup(<ClientSettingsPanel client={client} />);
    expect(html).toContain("Steam profile");
    expect(html).toContain('value="alice"');
  });

  it("shows what differs from the PC's settings", () => {
    const html = renderToStaticMarkup(<ClientSettingsPanel client={client} />);
    const values = [...html.matchAll(/<input[^>]*value="([^"]*)"/g)].map((match) => match[1]);
    expect(values).toEqual(["20", "default", "on", "off", "fps", "90", "alice"]);
  });

  it("asks for a frame rate only with a fixed limit", () => {
    const html = renderToStaticMarkup(<ClientSettingsPanel client={{ ...client, settings: { ...client.settings, frame_limit: "stream" } }} />);
    expect(html).not.toContain("Frames per second");
  });
});
