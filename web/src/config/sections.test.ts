import { describe, expect, it } from "vitest";
import fixture from "../api/schema.fixture.json";
import type { ConfigSchema, ConfigValues } from "../api/types";
import { setPath } from "./draft";
import { applies, conditionText, findSection, pageSections, runs, searchSettings, valueText } from "./sections";

const schema = fixture.schema as ConfigSchema;
const defaults = fixture.defaults as ConfigValues;
const field = (path: string) => schema.fields.find((candidate) => candidate.path === path)!;
const found = (query: string) => searchSettings(schema, query).flatMap((result) => result.fields.map((hit) => hit.path));

describe("settings menu", () => {
  const sections = pageSections(schema);

  it("opens on Video and leaves applications to their own page", () => {
    expect(findSection(sections, null).id).toBe("video");
    expect(findSection(sections, "nonsense").id).toBe("video");
    expect(sections.map((section) => section.id)).not.toContain("scanners");
    expect(findSection(sections, "scanners").id).toBe("video");
  });

  it("shows each group once", () => {
    expect(runs(sections, (section) => section.group).map((group) => group.key)).toEqual(["Streaming", "Games & desktop", "Access", "Server"]);
  });

  it("opens links to sections that were merged", () => {
    const opened = ["display", "keyboard", "frame_limit", "sandbox", "diagnostics", "desktop"].map((id) => findSection(sections, id).id);
    expect(opened).toEqual(["video", "input", "game_mode", "game_mode", "history", "desktop"]);
  });
});

describe("settings that depend on another", () => {
  it("apply with the value they belong to", () => {
    const parity = (mode: string) => applies(field("stream.video.fec_max_percentage"), setPath(defaults, "stream.video.fec_mode", mode));
    expect([parity("off"), parity("fixed"), parity("auto")]).toEqual([false, false, true]);
    expect(applies(field("name"), defaults)).toBe(true);
  });

  it("treat an unset setting as null", () => {
    expect(applies(field("stream.video.encrypt"), defaults)).toBe(true);
    expect(applies(field("stream.video.encrypt"), setPath(defaults, "stream.lan_encryption_mode", 0))).toBe(false);
  });

  it("apply when one application uses them", () => {
    const fps = field("frame_limit.fps");
    const off = setPath(defaults, "frame_limit.mode", "off");
    expect(applies(fps, off)).toBe(false);
    for (const list of ["application", "application_override", "application_scanner"]) {
      expect(applies(fps, setPath(off, list, [{ title: "A" }, { frame_limit_mode: "custom" }])), list).toBe(true);
    }
  });

  it("say what makes them apply", () => {
    expect(conditionText(field("frame_limit.fps"), schema)).toContain("Applies when Frame limit is Custom");
    expect(conditionText(field("compositor.virtual_connector_strategy"), schema)).toContain("Steam mode is Off");
    expect(conditionText(field("name"), schema)).toBeNull();
    // Every condition names a setting of the page, so the note is never blank.
    for (const candidate of schema.fields.filter((candidate) => candidate.applies_when.length > 0)) {
      expect(conditionText(candidate, schema), candidate.path).not.toMatch(/null|undefined/);
    }
  });
});

describe("settings search", () => {
  it("finds settings by name, key, choice and section, advanced ones included", () => {
    expect(found("hdr")).toContain("compositor.hdr");
    expect(found("stream.video.port")).toEqual(["stream.video.port"]);
    expect(found("NVENC")).toContain("stream.video.encoder");
    expect(found("frame limit")).toContain("frame_limit.mode");
    expect(found("sandbox")).toContain("sandbox.devices");
    expect(found("microphone port")).toEqual(["stream.audio.microphone_port"]);
  });

  it("needs every word and leaves out other pages' settings", () => {
    expect(found("hdr zebra")).toEqual([]);
    expect(found("library.auto_refresh")).toEqual([]);
  });
});

it("shows default values in words", () => {
  expect(valueText(field("stream.lan_encryption_mode"), 2)).toBe("Required");
  expect(valueText(field("stream.lan_encryption_mode"), null)).toBe("Not set");
  expect(valueText(field("compositor.hdr"), true)).toBe("On");
  expect(valueText(field("stream.timeout"), 60)).toBe("60 s");
  expect(valueText(field("compositor.gpu"), null)).toBe("empty");
});
