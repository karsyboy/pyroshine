import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import fixtureJson from "../api/profiles.fixture.json";
import type { ProfilesSnapshot, PairedClient } from "../api/types";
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

describe("a client's profile", () => {
  const page = (profile: string | null, opened: string | null = null) => {
    daemon.clients = { clients: [{ ...client, settings: { ...client.settings, profile } }], legacy_client_ids: [] };
    daemon.profiles = profile === null ? null : (fixtureJson as ProfilesSnapshot);
    return renderToStaticMarkup(<ClientsPage request={null} opened={opened} />);
  };

  it("is named in the list, and not mentioned on a PC without profiles", () => {
    expect(text(page("alex"))).toContain("Profile: AAlex");
    expect(page("alex")).toContain('href="#/profiles"');
    expect(page(null).toLowerCase()).not.toContain("profile");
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
    const html = renderToStaticMarkup(<ClientSettingsPanel client={client} />);
    expect(html.toLowerCase()).not.toMatch(/profile|desktop mode/);
  });

  it("opens with a link to the client", () => {
    expect(page("alex")).not.toContain("Highest bitrate");
    expect(page("alex", client.fingerprint)).toContain("Highest bitrate");
  });
});
