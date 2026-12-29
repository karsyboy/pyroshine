import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import fixtureJson from "../api/consoles.fixture.json";
import type { ConsolesSnapshot, PairedClient } from "../api/types";
import { DeviceChoices, type DeviceDraft } from "./ConsoleDevices";
import { DesktopDevices } from "./DesktopDevices";

const { consoles } = fixtureJson as ConsolesSnapshot;
const device = (label: string, id: string, console_choices: string[], desktop_mode = true) =>
  ({ label, fingerprint: id.repeat(32), settings: { console_choices, desktop_mode } }) as unknown as PairedClient;
const text = (html: string) => html.replace(/<style.*?<\/style>|<[^>]+>/g, "").replaceAll("&#x27;", "'");
const choices = (id: string, clients: PairedClient[], wanted: Record<string, boolean> = {}, keep: string[] = []) => {
  const draft: DeviceDraft = { wanted: new Map(Object.entries(wanted).map(([key, on]) => [key.repeat(32), on])), keepMain: new Set(keep.map((key) => key.repeat(32))) };
  return renderToStaticMarkup(<DeviceChoices id={id} clients={clients} consoles={consoles} draft={draft} onChange={() => {}} />);
};
const ticks = (html: string) => (html.match(/<input[^>]*type="checkbox"[^>]*>/g) ?? []).map((input) => (input.includes("disabled") ? "locked " : "") + (input.includes("checked") ? "on" : "off"));

const tablet = device("Tablet", "aa", []);
const tv = device("TV", "bb", ["alex", "@host"]);
const phone = device("Phone", "cc", ["alex"]);
const lost = device("Handheld", "dd", ["@none"]);

describe("the devices of a console", () => {
  it("are ticked, and say what they have now", () => {
    const html = choices("alex", [tablet, tv, phone, lost]);
    expect(ticks(html)).toEqual(["off", "on", "on", "off"]);
    expect(text(html)).toContain("TabletNow: Main console, by default");
    expect(text(html)).toContain("TVNow: Main console and Alex");
    expect(text(html)).toContain("HandheldNow: no console, so it is offered nothing");
    expect(html).not.toContain('role="alert"');
  });

  it("warn before a first console takes the Main console's place, and offer to keep it", () => {
    const html = choices("alex", [tablet, tv], { aa: true });
    expect(text(html)).toContain("Alex takes the place of the Main console. Tablet loses this PC's own Steam, its other applications and Desktop Mode.");
    expect(ticks(html)).toEqual(["on", "off", "on"]);
    const kept = choices("alex", [tablet, tv], { aa: true }, ["aa"]);
    expect(text(kept)).toContain("Tablet keeps the Main console, too");
    expect(text(kept)).not.toContain("loses");
    expect(ticks(kept)).toEqual(["on", "on", "on"]);
  });

  it("warn before a last console is taken, which brings the Main console", () => {
    const shown = text(choices("alex", [phone, tv], { cc: false, bb: false }));
    expect(shown).toContain("Phone has no other console, so it gets the Main console, with this PC's own Steam, its other applications and Desktop Mode.");
    expect(shown).not.toContain("TV has no other console");
    expect(text(choices("alex", [device("Phone", "cc", ["alex"], false)], { cc: false }))).toContain("with this PC's own Steam and its other applications.");
  });
});

describe("the devices of the Main console", () => {
  it("cannot lose it without another console", () => {
    const html = choices("@host", [tablet, device("Laptop", "ee", ["@host"]), tv, phone]);
    expect(ticks(html)).toEqual(["locked on", "locked on", "on", "off"]);
    expect(text(html).match(/To take the Main console away, give it another one/g)).toHaveLength(2);
  });

  it("warn what a device gets and loses with it", () => {
    const shown = text(choices("@host", [tv, phone], { bb: false, cc: true }));
    expect(shown).toContain("TV loses this PC's own Steam, its other applications and Desktop Mode. It keeps Alex.");
    expect(shown).toContain("Phone gets this PC's own Steam, its other applications and Desktop Mode.");
  });
});

it("a PC without paired devices says where to pair one", () => {
  expect(text(choices("alex", []))).toContain("Pair one under Clients.");
  expect(text(renderToStaticMarkup(<DesktopDevices clients={[]} onChange={() => {}} />))).toBe("No device is paired yet.");
});

it("Desktop Mode has a switch for each device with the Main console only", () => {
  const html = renderToStaticMarkup(<DesktopDevices clients={[tablet, { ...tv, settings: { ...tv.settings, desktop_mode: false } }, phone, lost]} onChange={() => {}} />);
  expect(ticks(html)).toEqual(["on", "off"]);
  expect(text(html)).toContain("Never for Phone and Handheld: they do not have the Main console.");
});
