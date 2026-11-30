import { describe, expect, it } from "vitest";
import { DEFAULT_SETTINGS, loadSettings, offeredCodecs, streamSize } from "./Play";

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
    expect(offeredCodecs(["hevc", "h264", "av1"])).toEqual(["hevc", "h264"]);
  });
});
