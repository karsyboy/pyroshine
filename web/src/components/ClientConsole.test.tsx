import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import fixtureJson from "../api/consoles.fixture.json";
import type { ClientSettings, Console, ConsolesSnapshot } from "../api/types";
import { ClientConsole, consoleHelp } from "./ClientConsole";

const { consoles } = fixtureJson as ConsolesSnapshot;
const none: ClientSettings = {
  max_bitrate_kbps: null,
  adaptive_bitrate: null,
  frame_limit: null,
  night_mode: null,
  headphone_surround: null,
  console: null,
  console_choices: [],
  console_only: false,
};
const render = (settings: Partial<ClientSettings> = {}, all: Console[] = consoles) =>
  renderToStaticMarkup(<ClientConsole settings={{ ...none, ...settings }} consoles={all} busy={false} onChange={() => {}} />);
/// Each checkbox and switch in order: checked, disabled.
const boxes = (html: string) => [...html.matchAll(/<input[^>]*type="checkbox"[^>]*>/g)].map(([input]) => [input.includes('checked=""'), input.includes('disabled=""')]);

describe("a device's console", () => {
  it("is one field with this PC's own Steam while there are no consoles", () => {
    const html = render({}, []);
    expect(html).toContain("This PC&#x27;s own Steam");
    expect(html).toContain('href="#/consoles"');
    expect(html).not.toContain("May switch between");
    expect(boxes(html)).toEqual([]);
  });

  it("says whose sign-in and saves games use", () => {
    expect(consoleHelp(null, consoles)).toContain("this PC's own sign-in");
    expect(consoleHelp("sam", consoles)).toContain("lists and plays the Steam games of Sam");
  });

  it("offers this PC and every console to switch between", () => {
    const html = render({ console: "alex", console_choices: ["@host", "alex"], console_only: true });
    expect(boxes(html)).toEqual([[true, false], [true, false], [false, false], [false, false], [true, false]]);
    expect(html).not.toContain("cannot switch back");
  });

  it("says when the device cannot come back to its console", () => {
    expect(render({ console: "alex", console_choices: ["sam"] })).toContain("Alex is not chosen here");
    expect(render({ console_choices: ["sam"] })).toContain("This PC is not chosen here");
  });

  it("limits a device only to a console that it has", () => {
    expect(boxes(render()).at(-1)).toEqual([false, true]);
    expect(render()).toContain("Choose a console first.");
    expect(boxes(render({ console: "sam" })).at(-1)).toEqual([false, false]);
  });

  it("says when a limited device is offered nothing", () => {
    expect(render({ console_only: true })).toContain("offered nothing now");
    expect(render({ console_only: true }, [])).toContain("offered nothing now");
    expect(render({ console_only: true, console_choices: ["gone"] })).toContain("offered nothing now");
    expect(render({ console_only: true, console_choices: ["sam"] })).not.toContain("offered nothing now");
  });

  it("warns that a limited device can still open this PC's own Steam", () => {
    expect(render({ console_only: true, console_choices: ["@host", "sam"] })).toContain("own Steam.</p>");
    expect(render({ console_only: true, console_choices: ["sam"] })).not.toContain("own Steam.</p>");
  });

  it("can drop a console that this PC does not have", () => {
    const html = render({ console_choices: ["gone"] });
    expect(html).toContain("gone (not on this PC)");
    expect(boxes(html)[4]).toEqual([true, false]);
  });
});
