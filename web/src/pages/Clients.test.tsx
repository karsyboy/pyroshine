import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import fixtureJson from "../api/profiles.fixture.json";
import type { ClientProfile, ProfilesSnapshot, PairedClient } from "../api/types";
import { ClientProfiles, ClientSettingsPanel, ClientsPage, RevokedProfiles, PermissionsPanel } from "./Clients";

const daemon = vi.hoisted(() => ({
  notify: () => {},
  clients: null as { clients: PairedClient[]; legacy_client_ids: string[] } | null,
  profiles: null as ProfilesSnapshot | null,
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
  settings: { max_bitrate_kbps: 20000, adaptive_bitrate: null, frame_limit: { fps: 90 }, night_mode: true, headphone_surround: false, profile: "alex", profile_choices: ["alex"], desktop_mode: true },
};

const text = (html: string) => html.replace(/<style.*?<\/style>|<[^>]+>/g, "").replaceAll("&#x27;", "'");

describe("client permissions", () => {
  it("shows one switch per permission in its stored state", () => {
    const html = renderToStaticMarkup(<PermissionsPanel client={client} />);
    const switches = html.match(/<input[^>]*type="checkbox"[^>]*>/g) ?? [];
    expect(switches).toHaveLength(Object.keys(client.permissions).length);
    expect(switches.map((input) => input.includes("checked"))).toEqual([true, false, true, true, true, false, false, false, false, false]);
    expect(html).toContain("Use other devices&#x27; sessions");
  });
});

const panel = (device = client) => renderToStaticMarkup(
  <ClientSettingsPanel client={device} busy={false} change={async () => true} />,
);

describe("client stream settings", () => {
  const withProfile = (profile: Partial<ClientProfile>, legacy = false): PairedClient => ({
    ...client,
    legacy_moonlight_tvos_workaround: legacy,
    settings: { ...client.settings, stream_profile: { family: "auto", compatibility: "auto", ...profile } },
  });

  const controllerLabel = "Apple GameController Share and Options workaround";
  const toggle = (html: string, label: string) => html.match(/<input[^>]*type="checkbox"[^>]*>/g)
    ?.find((input) => input.includes(`aria-label="${label}"`));

  it("shows both workarounds for every family and device, with each switch after its label", () => {
    for (const device of [client, withProfile({ family: "nightjar", device: "tv" }), withProfile({ family: "moonlight_apple", device: "smartphone" })]) {
      const html = panel(device);
      for (const label of ["Cursor in video", controllerLabel]) {
        expect(toggle(html, label)).toBeDefined();
        expect(html.indexOf(`>${label}<`)).toBeGreaterThan(-1);
        expect(html.indexOf(`>${label}<`)).toBeLessThan(html.indexOf(`aria-label="${label}"`));
      }
    }
  });

  it("uses the saved toggle states and lets an explicit choice override the old controller default", () => {
    const defaults = panel();
    expect(toggle(defaults, "Cursor in video")).not.toContain("checked");
    expect(toggle(defaults, controllerLabel)).not.toContain("checked");
    expect(toggle(panel(withProfile({}, true)), controllerLabel)).toContain("checked");
    const saved = panel(withProfile({ cursor_in_video: true, moonlight_tvos_workaround: false }, true));
    expect(toggle(saved, "Cursor in video")).toContain("checked");
    expect(toggle(saved, controllerLabel)).not.toContain("checked");
  });

  it("shows what differs from the PC's settings", () => {
    const html = panel();
    const values = [...html.matchAll(/<input[^>]*value="([^"]*)"/g)].map((match) => match[1]);
    expect(values.slice(0, 8)).toEqual(["auto", "auto", "20", "default", "fps", "90", "on", "off"]);
  });

  it("keeps device type beside the client name and describes inherited Auto HDR overrides once", () => {
    const html = panel();
    expect(html).not.toContain("Device type");
    expect(html.match(/placeholder="Inherit"/g)).toHaveLength(6);
    expect(html.match(/Leave an override blank/g)).toHaveLength(1);
  });

  it("keeps the fixed FPS field visible and disables it in other modes", () => {
    const fps = (html: string) => html.match(/<input[^>]*min="10"[^>]*>/)?.[0];
    const fixed = fps(panel());
    expect(fixed).toContain('value="90"');
    expect(fixed).not.toContain('disabled=""');
    const stream = fps(panel({ ...client, settings: { ...client.settings, frame_limit: "stream" } }));
    expect(stream).toContain('disabled=""');
  });

  it("keeps luminance and Auto HDR overrides visible when disabled", () => {
    const html = panel({
      ...client,
      settings: { ...client.settings, stream_profile: { family: "auto", compatibility: "auto", auto_hdr_veto: true } },
    });
    const numericInputs = html.match(/<input[^>]*type="number"[^>]*>/g) ?? [];
    expect(numericInputs.filter((input) => input.includes('disabled=""'))).toHaveLength(9);
    expect(html).toContain('aria-label="Manual display luminance"');
    expect(html).toContain('aria-label="Auto HDR overrides"');
  });
});

describe("a client's profile", () => {
  it("counts each non-default setting and respects the inherited controller default", () => {
    const renderCount = (profile: Partial<ClientProfile> = {}, legacy = false, overrides: Partial<PairedClient["settings"]> = {}) => {
      daemon.clients = {
        clients: [{
          ...client,
          legacy_moonlight_tvos_workaround: legacy,
          settings: {
            ...client.settings,
            max_bitrate_kbps: null,
            frame_limit: null,
            night_mode: null,
            headphone_surround: null,
            stream_profile: { family: "auto", compatibility: "auto", ...profile },
            ...overrides,
          },
        }],
        legacy_client_ids: [],
      };
      daemon.profiles = null;
      return text(renderToStaticMarkup(<ClientsPage request={null} />)).match(/Settings \(\d+\)/)?.[0];
    };

    expect(renderCount({ cursor_in_video: false, moonlight_tvos_workaround: false })).toBeUndefined();
    expect(renderCount({ cursor_in_video: true })).toBe("Settings (1)");
    expect(renderCount({ moonlight_tvos_workaround: true })).toBe("Settings (1)");
    expect(renderCount({ cursor_in_video: true, moonlight_tvos_workaround: true })).toBe("Settings (2)");
    expect(renderCount({}, true)).toBeUndefined();
    expect(renderCount({ moonlight_tvos_workaround: true }, true)).toBeUndefined();
    expect(renderCount({ moonlight_tvos_workaround: false }, true)).toBe("Settings (1)");
    expect(renderCount({
      family: "nightjar",
      compatibility: "standard",
      cursor_in_video: true,
      moonlight_tvos_workaround: true,
      luminance: { min_nits: 0.2, max_nits: 1500, max_average_nits: 1500 },
      auto_hdr_veto: true,
      auto_hdr_tuning: { peak_nits: 1000, intensity_percent: 0 },
    }, false, { headphone_surround: false, frame_limit: { fps: 90 } })).toBe("Settings (10)");
  });

  it("shows the active profile once below the connection dates, even with settings closed", () => {
    const active: PairedClient = {
      ...client,
      paired_at_ms: 1000,
      last_seen_ms: 2000,
      last_address: "192.0.2.1",
      authorized_profile: {
        family: "nightjar",
        family_source: "manual",
        compatibility: "auto",
        luminance: { source: "client", limits: { min_nits: 0.2, max_nits: 1500, max_average_nits: 1500 } },
      },
    };
    daemon.clients = { clients: [active], legacy_client_ids: [] };
    daemon.profiles = null;
    for (const opened of [null, active.fingerprint]) {
      const html = text(renderToStaticMarkup(<ClientsPage request={null} opened={opened} />));
      expect(html).toMatch(/Paired .*Last seen .* from 192\.0\.2\.1Active profile: Nightjar \(manual\) · Automatic · Client: 0\.2–1500 nit · 1500 nit max average/);
      expect(html.match(/Active profile:/g)).toHaveLength(1);
    }
    expect(panel(active)).not.toContain("Active profile:");
  });

  const page = (profile: string | null, opened: string | null = null, stream_profile = client.settings.stream_profile) => {
    daemon.clients = { clients: [{ ...client, settings: { ...client.settings, profile, stream_profile } }], legacy_client_ids: [] };
    daemon.profiles = profile === null ? null : (fixtureJson as ProfilesSnapshot);
    return renderToStaticMarkup(<ClientsPage request={null} opened={opened} />);
  };

  it("labels an explicit family and offers a device type change on the row", () => {
    const html = page(null, null, { family: "nightjar", compatibility: "auto", device: "smartphone" });
    expect(text(html)).toContain("Family: Nightjar");
    expect(html).toContain('aria-label="Change device type: Smartphone"');
    const automatic = page(null, null, { family: "auto", compatibility: "auto" });
    expect(text(automatic)).not.toContain("Family:");
    expect(text(automatic)).not.toContain("Compatibility:");
    expect(automatic).toContain('aria-label="Change device type: Generic"');
    const explicit = page(null, null, { family: "nightjar", compatibility: "standard" });
    expect(text(explicit)).toContain("Family: NightjarCompatibility: Standard");
    const compatibilityOnly = page(null, null, { family: "auto", compatibility: "foundation" });
    expect(text(compatibilityOnly)).toContain("Compatibility: Foundation Sunshine");
    expect(text(compatibilityOnly)).not.toContain("Family:");
  });

  it("is named in the list, and not mentioned on a PC without profiles", () => {
    expect(text(page("alex"))).toContain("Profile: AAlex");
    expect(page("alex")).toContain('href="#/profiles"');
    expect(page(null).toLowerCase()).not.toContain("Profile:");
  });

  it("is all of them, or the Main profile, or none at all", () => {
    const shown = (profile_choices: string[], snapshot: ProfilesSnapshot | null = fixtureJson as ProfilesSnapshot) =>
      renderToStaticMarkup(<ClientProfiles client={{ ...client, settings: { ...client.settings, profile_choices } }} snapshot={snapshot} />);
    // Alex has the letter, the others a picture.
    expect(text(shown(["sam", "@host", "alex"]))).toContain("Profiles: Main profile, AAlex and Sam");
    expect(shown(["sam", "@host", "alex"]).match(/<img[^>]*src="[^"]*"/g)?.map((image) => image.split("icon=")[1])).toEqual(['tv"', 'rocket&amp;color=%23d05a3f"']);
    expect(text(shown([]))).toContain("Profile: Main profile");
    expect(text(shown(["@none"], null))).toContain("No profile: it is offered nothing");
    expect(shown([], null)).toBe("");
  });

  it("is said to go when the device is revoked", () => {
    const { profiles } = fixtureJson as ProfilesSnapshot;
    const revoked = (...profile_choices: string[]) =>
      text(renderToStaticMarkup(<RevokedProfiles client={{ ...client, settings: { ...client.settings, profile_choices, desktop_mode: false } }} profiles={profiles} />));
    expect(revoked("alex")).toBe(
      "It also loses the profile that you gave it (Alex): if it pairs again, it has the Main profile, with this PC's own Steam and other applications, and Desktop Mode, until you choose others. What is in that profile stays on this PC.",
    );
    expect(revoked("alex", "sam", "@host")).toContain("the profiles that you gave it (Alex and Sam): if it pairs again, it has only the Main profile, until");
    expect(revoked("@none")).toMatch(/^If it pairs again, it has the Main profile, with/);
    expect(revoked() + revoked("@host")).toBe("");
  });

  it("is not among the device's settings", () => {
    const html = panel();
    expect(html).not.toMatch(/Main profile|Desktop Mode/);
  });

  it("opens with a link to the client", () => {
    expect(page("alex")).not.toContain("Highest bitrate");
    expect(page("alex", client.fingerprint)).toContain("Highest bitrate");
  });
});
