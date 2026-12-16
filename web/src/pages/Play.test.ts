import { describe, expect, it } from "vitest";
import {
  DEFAULT_SETTINGS,
  effectiveSettings,
  loadAppSettings,
  loadRecent,
  loadSettings,
  markPlayed,
  moveSelection,
  offeredCodecs,
  playOrder,
  pyrowaveBitrateMbps,
  settingsDifferences,
  settingsSummary,
  streamSize,
} from "./Play";
import { padActions } from "../components/gamepad";

describe("play settings", () => {
  it("fall back to the defaults when nothing or garbage is stored", () => {
    expect(loadSettings(null)).toEqual(DEFAULT_SETTINGS);
    expect(loadSettings({ getItem: () => "{not json" })).toEqual(DEFAULT_SETTINGS);
  });

  it("keep stored values over the defaults", () => {
    const stored = loadSettings({ getItem: () => JSON.stringify({ fps: 120, codec: "av1" }) });
    expect(stored.fps).toBe(120);
    expect(stored.codec).toBe("av1");
    expect(stored.bitrateMbps).toBe(DEFAULT_SETTINGS.bitrateMbps);
  });
});

describe("stream size", () => {
  const screen = { width: 1366, height: 769, ratio: 1.25 };

  it("uses this screen's pixels, made even for 4:2:0 codecs", () => {
    expect(streamSize("screen", screen)).toEqual({ width: 1708, height: 962 });
  });

  it("uses a chosen resolution as it is", () => {
    expect(streamSize("2560x1440", screen)).toEqual({ width: 2560, height: 1440 });
  });
});

describe("offered codecs", () => {
  it("leave out AV1, which Chromium refuses from Pixelforge", () => {
    expect(offeredCodecs(["hevc", "h264", "av1"], [])).toEqual(["hevc", "h264"]);
  });

  it("offer PyroWave only when the browser decodes it and the host encodes it", () => {
    expect(offeredCodecs(["hevc", "pyrowave"], ["hevc", "pyrowave"])).toEqual(["hevc", "pyrowave"]);
    expect(offeredCodecs(["hevc", "pyrowave"], ["hevc"])).toEqual(["hevc"]);
    expect(offeredCodecs(["hevc"], ["hevc", "pyrowave"])).toEqual(["hevc"]);
  });

  it("defers Desktop Mode PyroWave support to the desktop GPU probe", () => {
    expect(offeredCodecs(["hevc", "pyrowave", "av1"], ["h264"], true)).toEqual(["hevc", "pyrowave"]);
    expect(offeredCodecs(["hevc"], ["pyrowave"], true)).toEqual(["hevc"]);
  });
});

describe("PyroWave bitrate", () => {
  it("takes 1 bit per pixel, 1.5 with full chroma, within 20 to 500 Mb/s", () => {
    expect(pyrowaveBitrateMbps(1920, 1080, 60, false)).toBe(124);
    expect(pyrowaveBitrateMbps(1920, 1080, 60, true)).toBe(187);
    expect(pyrowaveBitrateMbps(640, 360, 30, false)).toBe(20);
    expect(pyrowaveBitrateMbps(3840, 2160, 120, true)).toBe(500);
  });
});

describe("console navigation", () => {
  it("moves along a row and stops at the ends", () => {
    expect(moveSelection(0, 5, 3, -1, 0)).toBe(0);
    expect(moveSelection(1, 5, 3, 1, 0)).toBe(2);
    expect(moveSelection(4, 5, 3, 1, 0)).toBe(4);
  });

  it("keeps the column up and down, and lands on the last item below a short row", () => {
    expect(moveSelection(4, 8, 3, 0, -1)).toBe(1);
    expect(moveSelection(1, 8, 3, 0, -1)).toBe(1);
    expect(moveSelection(2, 5, 3, 0, 1)).toBe(4);
    expect(moveSelection(4, 5, 3, 0, 1)).toBe(4);
    expect(moveSelection(0, 0, 3, 1, 0)).toBe(0);
  });

  it("reads gamepads: D-pad or stick to move, A to play, B back, Y or Start for settings", () => {
    const pad = (pressed: number[], axes: number[] = [0, 0]) => ({
      buttons: Array.from({ length: 17 }, (_, index) => ({ pressed: pressed.includes(index), touched: false, value: 0 })),
      axes,
    });
    expect([...padActions([pad([0, 14])])].sort()).toEqual(["accept", "left"]);
    expect([...padActions([null, pad([], [0.9, -0.9])])].sort()).toEqual(["right", "up"]);
    expect([...padActions([pad([9]), pad([1])])].sort()).toEqual(["back", "menu"]);
    expect(padActions([pad([], [0.3, 0.3])]).size).toBe(0);
  });
});

describe("settings summary", () => {
  it("names what the next stream asks for", () => {
    expect(settingsSummary(DEFAULT_SETTINGS, null)).toBe("This screen · 60 FPS · 20 Mb/s · Automatic codec");
    expect(settingsSummary({ ...DEFAULT_SETTINGS, resolution: "1920x1080", hdr: true }, "HEVC")).toBe("1920 × 1080 · 60 FPS · 20 Mb/s · HEVC · HDR");
    expect(settingsSummary({ ...DEFAULT_SETTINGS, codec: "pyrowave", yuv444: true, bitrateMbps: 187 }, "PyroWave")).toBe(
      "This screen · 60 FPS · 187 Mb/s · PyroWave · 4:4:4",
    );
  });
});

describe("per-game settings", () => {
  const { fullscreen: _device, ...base } = DEFAULT_SETTINGS;

  it("load only object entries and fill options added since", () => {
    const stored = loadAppSettings({ getItem: () => JSON.stringify({ "steam:1": { fps: 120, fullscreen: false }, bad: 3, list: [] }) });
    expect(Object.keys(stored)).toEqual(["steam:1"]);
    expect(stored["steam:1"]).toEqual({ ...base, fps: 120 });
    expect(loadAppSettings({ getItem: () => "[1]" })).toEqual({});
    expect(loadAppSettings({ getItem: () => "{not json" })).toEqual({});
  });

  it("apply to their game only, with this device's full screen choice", () => {
    const defaults = { ...DEFAULT_SETTINGS, fullscreen: false };
    const apps = { "steam:1": { ...base, fps: 120 } };
    expect(effectiveSettings(defaults, apps, "steam:1")).toEqual({ ...base, fps: 120, fullscreen: false });
    expect(effectiveSettings(defaults, apps, "steam:2")).toBe(defaults);
    expect(effectiveSettings(defaults, apps, null)).toBe(defaults);
  });

  it("name how they differ from the defaults", () => {
    const name = (codec: string) => codec.toUpperCase();
    expect(settingsDifferences(base, base, name)).toEqual([]);
    expect(settingsDifferences({ ...base, fps: 120, codec: "pyrowave", yuv444: true, rawMouse: false }, base, name)).toEqual([
      "120 FPS",
      "PYROWAVE",
      "4:4:4",
      "Accelerated mouse",
    ]);
  });
});

describe("recently played", () => {
  it("keeps the most recent first, once each", () => {
    expect(markPlayed(["a", "b", "c"], "c")).toEqual(["c", "a", "b"]);
    expect(markPlayed([], "a")).toEqual(["a"]);
    expect(loadRecent({ getItem: () => JSON.stringify(["a", 3, "b"]) })).toEqual(["a", "b"]);
    expect(loadRecent({ getItem: () => "{}" })).toEqual([]);
  });

  it("orders the shelf: running game, recent games, then the rest by name", () => {
    const app = (key: string, id: number, title: string) => ({ key, id, title });
    const apps = [app("d", 4, "Delta"), app("a", 1, "Alpha"), app("c", 3, "Charlie"), app("b", 2, "Bravo")];
    expect(playOrder(apps, ["c", "b"], null).map((a) => a.key)).toEqual(["c", "b", "a", "d"]);
    expect(playOrder(apps, ["c", "b"], 4).map((a) => a.key)).toEqual(["d", "c", "b", "a"]);
    expect(playOrder(apps, [], null).map((a) => a.key)).toEqual(["a", "b", "c", "d"]);
  });
});
