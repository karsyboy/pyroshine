import { describe, expect, it } from "vitest";
import { DEFAULT_SETTINGS, loadSettings, moveSelection, offeredCodecs, pyrowaveBitrateMbps, settingsSummary, streamSize } from "./Play";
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
