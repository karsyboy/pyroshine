import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import fixtureJson from "../api/profiles.fixture.json";
import type { ProfilesSnapshot, PairedClient } from "../api/types";
import { DeviceChoices, type DeviceDraft } from "./ProfileDevices";
import { DesktopDevices } from "./DesktopDevices";

const { profiles } = fixtureJson as ProfilesSnapshot;
const device = (label: string, id: string, profile_choices: string[], desktop_mode = true) =>
  ({ label, fingerprint: id.repeat(32), settings: { profile_choices, desktop_mode } }) as unknown as PairedClient;
const text = (html: string) => html.replace(/<style.*?<\/style>|<[^>]+>/g, "").replaceAll("&#x27;", "'");
const choices = (id: string, clients: PairedClient[], wanted: Record<string, boolean> = {}, keep: string[] = []) => {
  const draft: DeviceDraft = { wanted: new Map(Object.entries(wanted).map(([key, on]) => [key.repeat(32), on])), keepMain: new Set(keep.map((key) => key.repeat(32))) };
  return renderToStaticMarkup(<DeviceChoices id={id} clients={clients} profiles={profiles} draft={draft} onChange={() => {}} />);
};
const ticks = (html: string) => (html.match(/<input[^>]*type="checkbox"[^>]*>/g) ?? []).map((input) => (input.includes("disabled") ? "locked " : "") + (input.includes("checked") ? "on" : "off"));

const tablet = device("Tablet", "aa", []);
const tv = device("TV", "bb", ["alex", "@host"]);
const phone = device("Phone", "cc", ["alex"]);
const lost = device("Handheld", "dd", ["@none"]);

describe("the devices of a profile", () => {
  it("are ticked, and say what they have now", () => {
    const html = choices("alex", [tablet, tv, phone, lost]);
    expect(ticks(html)).toEqual(["off", "on", "on", "off"]);
    expect(text(html)).toContain("TabletNow: Main profile, by default");
    expect(text(html)).toContain("TVNow: Main profile and Alex");
    expect(text(html)).toContain("HandheldNow: no profile, so it is offered nothing");
    expect(html).not.toContain('role="alert"');
  });

  it("warn before a first profile takes the Main profile's place, and offer to keep it", () => {
    const html = choices("alex", [tablet, tv], { aa: true });
    expect(text(html)).toContain("Alex takes the place of the Main profile. Tablet loses this PC's own Steam and other applications, and Desktop Mode.");
    expect(ticks(html)).toEqual(["on", "off", "on"]);
    const kept = choices("alex", [tablet, tv], { aa: true }, ["aa"]);
    expect(text(kept)).toContain("Tablet keeps the Main profile, too");
    expect(text(kept)).not.toContain("loses");
    expect(ticks(kept)).toEqual(["on", "on", "on"]);
  });

  it("warn before a last profile is taken, which brings the Main profile", () => {
    const shown = text(choices("alex", [phone, tv], { cc: false, bb: false }));
    expect(shown).toContain("Phone has no other profile, so it gets the Main profile, with this PC's own Steam and other applications, and Desktop Mode.");
    expect(shown).not.toContain("TV has no other profile");
    expect(text(choices("alex", [device("Phone", "cc", ["alex"], false)], { cc: false }))).toContain("with this PC's own Steam and other applications.");
  });
});

describe("the devices of the Main profile", () => {
  it("cannot lose it without another profile", () => {
    const html = choices("@host", [tablet, device("Laptop", "ee", ["@host"]), tv, phone]);
    expect(ticks(html)).toEqual(["locked on", "locked on", "on", "off"]);
    expect(text(html).match(/To take the Main profile away, give it another one/g)).toHaveLength(2);
  });

  it("warn what a device gets and loses with it", () => {
    const shown = text(choices("@host", [tv, phone], { bb: false, cc: true }));
    expect(shown).toContain("TV loses this PC's own Steam and other applications, and Desktop Mode. It keeps Alex.");
    expect(shown).toContain("Phone gets this PC's own Steam and other applications, and Desktop Mode.");
  });
});

it("a PC without paired devices says where to pair one", () => {
  expect(text(choices("alex", []))).toContain("Pair one under Clients.");
  expect(text(renderToStaticMarkup(<DesktopDevices clients={[]} onChange={() => {}} />))).toBe("No device is paired yet.");
});

it("Desktop Mode has a switch for each device with the Main profile only", () => {
  const html = renderToStaticMarkup(<DesktopDevices clients={[tablet, { ...tv, settings: { ...tv.settings, desktop_mode: false } }, phone, lost]} onChange={() => {}} />);
  expect(ticks(html)).toEqual(["on", "off"]);
  expect(text(html)).toContain("Never for Phone and Handheld: they do not have the Main profile.");
});
