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
  it("offers Dolby Vision in Video with HDR on and starts with Dolby Vision off", () => {
    const dolbyVision = field("compositor.dolby_vision");
    const compositor = defaults.compositor as Record<string, unknown>;
    expect(dolbyVision.section).toBe("video");
    expect(compositor.dolby_vision).toBe(false);
    expect(applies(dolbyVision, defaults)).toBe(true);
    expect(applies(dolbyVision, setPath(defaults, "compositor.hdr", false))).toBe(false);
  });

  it("apply with the value they belong to", () => {
    const parity = (mode: string) => applies(field("stream.video.fec_max_percentage"), setPath(defaults, "stream.video.fec_mode", mode));
    expect([parity("off"), parity("fixed"), parity("auto")]).toEqual([false, false, true]);
    expect(applies(field("name"), defaults)).toBe(true);
  });

  it("treat an unset setting as null", () => {
    const home = "stream.control.gamepad.home_button";
    expect(applies(field(`${home}.hold_ms`), defaults)).toBe(true);
    expect(applies(field(`${home}.hold_ms`), setPath(defaults, `${home}.trigger`, "disabled"))).toBe(false);
  });

  it("apply when one application uses them", () => {
    const fps = field("frame_limit.fps");
    const off = setPath(defaults, "frame_limit.mode", "off");
    expect(applies(fps, off)).toBe(false);
    for (const list of ["application", "application_override", "application_scanner"]) {
      expect(applies(fps, setPath(off, list, [{ title: "A" }, { frame_limit_mode: "custom" }])), list).toBe(true);
    }
  });

  it("offers model-specific controller choices and separate Auto fallbacks", () => {
    const prefix = "stream.control.gamepad";
    const controller = field(`${prefix}.emulation`).kind;
    const transport = field(`${prefix}.sony_transport`);
    const xbox = field(`${prefix}.xbox_fallback`);
    const playstation = field(`${prefix}.playstation_fallback`);
    const motion = field(`${prefix}.motion_profile`);
    if (controller.type !== "choice" || transport.kind.type !== "choice" || xbox.kind.type !== "choice" || playstation.kind.type !== "choice" || motion.kind.type !== "choice") {
      throw new Error("Controller settings should be choices");
    }
    expect(controller.options.filter((option) => !option.legacy).map((option) => option.label)).toEqual([
      "Automatic", "Xbox Wireless Controller", "Xbox Elite Wireless Controller Series 2",
      "DUALSHOCK 4", "DualSense", "DualSense Edge", "Nintendo Switch Pro Controller",
      "Steam Controller (2015)", "Steam Controller (2026)", "Steam Deck",
    ]);
    expect(controller.options.filter((option) => option.legacy).map((option) => option.value)).toEqual(["playstation"]);
    expect(transport.kind.options.map((option) => option.value)).toEqual(["bluetooth", "usb"]);
    expect(applies(transport, setPath(defaults, `${prefix}.emulation`, "dualsense"))).toBe(true);
    expect(xbox.kind.options.map((option) => option.label)).toEqual([
      "Xbox Wireless Controller", "Xbox Elite Wireless Controller Series 2",
    ]);
    expect(playstation.kind.options.map((option) => option.label)).toEqual(["DUALSHOCK 4", "DualSense", "DualSense Edge"]);
    expect(motion.kind.options.map((option) => option.label)).toContain("DualSense Edge");
    const forced = setPath(defaults, `${prefix}.emulation`, "xbox");
    expect(applies(xbox, forced)).toBe(false);
    expect(applies(xbox, setPath(forced, "application_override", [{ gamepad_emulation: "auto" }]))).toBe(true);
    expect(applies(playstation, forced)).toBe(false);
    expect(applies(playstation, setPath(forced, "application", [{ gamepad_emulation: "auto" }]))).toBe(true);
  });

  it("keeps the tvOS workaround available with a forced controller and native touchpad", () => {
    const path = "stream.control.gamepad.moonlight_tvos_workaround";
    const workaround = field(path);
    expect(workaround.kind.type).toBe("bool");
    expect(fixture.defaults.stream.control.gamepad.moonlight_tvos_workaround).toBe(false);
    expect(applies(workaround, setPath(defaults, "stream.control.gamepad.emulation", "xbox"))).toBe(true);
    expect(found("tvOS")).toContain(path);
  });

  it("shows the shortcut in all modes and gestures when Native can cycle", () => {
    const prefix = "stream.control.gamepad";
    const mode = field(`${prefix}.touchpad_mode`);
    if (mode.kind.type !== "choice") throw new Error("Touchpad mode should be a choice");
    expect(mode.kind.options.map((option) => option.value)).toEqual(["native", "mouse", "both"]);
    const modifier = field(`${prefix}.touchpad_options_switch`);
    const scroll = field(`${prefix}.touchpad_scroll`);
    expect(applies(modifier, defaults)).toBe(true);
    expect(applies(scroll, defaults)).toBe(false);
    if (modifier.kind.type !== "choice") throw new Error("Touchpad shortcut should be a choice");
    expect(modifier.kind.options.map((option) => option.label)).toEqual(["Disabled", "Share", "Options", "L3 + R3"]);
    for (const value of ["share", "options", "l3_r3"]) {
      expect(applies(scroll, setPath(defaults, modifier.path, value))).toBe(true);
    }
    const both = setPath(defaults, `${prefix}.touchpad_mode`, "both");
    expect(applies(modifier, both)).toBe(true);
    expect(applies(scroll, both)).toBe(true);
  });

  it("shows host Auto HDR controls under Picture only while their modes apply", () => {
    const hdr = field("compositor.hdr");
    const mode = field("compositor.auto_hdr.auto_hdr_mode");
    const backend = field("compositor.auto_hdr.auto_hdr_backend");
    const gpu = field("compositor.gpu");
    const hdrOn = setPath(defaults, hdr.path, true);
    expect([hdr, mode, backend].map(({ heading }) => heading)).toEqual(["Picture", "Picture", "Picture"]);
    expect(gpu.heading).toBe("Capture and encoding");
    expect([hdr, mode, backend, gpu].map((item) => schema.fields.indexOf(item))).toEqual(
      [hdr, mode, backend, gpu].map((item) => schema.fields.indexOf(item)).sort((a, b) => a - b),
    );
    expect(applies(mode, hdrOn)).toBe(true);
    expect(applies(backend, setPath(hdrOn, mode.path, null))).toBe(true);
    expect(applies(backend, setPath(hdrOn, mode.path, "explicit_sdr"))).toBe(true);
    expect(applies(backend, setPath(hdrOn, mode.path, "off"))).toBe(false);
    const hdrOff = setPath(hdrOn, hdr.path, false);
    expect(applies(mode, hdrOff)).toBe(false);
    expect(applies(backend, hdrOff)).toBe(false);
  });

  it("say what makes them apply", () => {
    expect(conditionText(field("frame_limit.fps"), schema)).toContain("Applies when Frame limit is Custom");
    expect(conditionText(field("desktop.disconnect_grace_secs"), schema)).toContain(" is On");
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
