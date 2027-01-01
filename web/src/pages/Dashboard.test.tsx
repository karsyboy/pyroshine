import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import fixtureJson from "../api/session.fixture.json";
import type { AudioDetails, CaptureStats, GpuStats, SessionSnapshot, StreamStats } from "../api/types";
import { setPreference } from "../state/preferences";
import { DashboardPage } from "./Dashboard";

const daemon = vi.hoisted(() => ({
  connected: true,
  loaded: true,
  server: null,
  session: null as SessionSnapshot | null,
  stats: null,
  history: [],
}));
vi.mock("../state/daemon", () => ({ useDaemon: () => daemon, useNow: () => 2000 }));

// JSON imports widen string unions (`steam_game.state`); the Rust DTO test
// keeps the fixture valid.
const fixture = fixtureJson as SessionSnapshot;

function render(snapshot: SessionSnapshot) {
  daemon.session = snapshot;
  return renderToStaticMarkup(<DashboardPage navigate={() => {}} />);
}

describe("foreground session display", () => {
  // This shared JSON also round-trips through the Rust DTO contract test.
  const snapshot: SessionSnapshot = { ...fixture, phase: "client_disconnected" };

  it("shows the foreground prominently in a retained session and preserves Moonlight identity", () => {
    const html = render(snapshot);
    expect(html).toMatch(/<h5[^>]*>Grim Dawn<\/h5>/);
    expect(html).toContain("Foreground application");
    expect(html).toContain("Moonlight application");
    expect(html).toContain("Steam");
    expect(html).toContain("Application ID");
    expect(html).toContain("42");
  });

  it("updates the displayed title within the same session", () => {
    const session = snapshot.session!;
    for (const title of ["Grim Dawn", "Grim Dawn - Running", "Steam"]) {
      const html = render({ ...snapshot, session: { ...session, foreground_application: { title } } });
      expect(html).toMatch(new RegExp(`<h5[^>]*>${title}<\\/h5>`));
    }
    expect(session.application).toEqual({ id: 42, title: "Steam" });
  });

  it("falls back while the foreground is unknown", () => {
    const html = render({ ...snapshot, session: { ...snapshot.session!, foreground_application: null } });
    expect(html).toMatch(/<h5[^>]*>Steam<\/h5>/);
  });
});

describe("profile of the session", () => {
  const snapshot: SessionSnapshot = { ...fixture, phase: "streaming" };

  it("is named beside the title and in the details", () => {
    const html = render({ ...snapshot, session: { ...snapshot.session!, profile: { id: "alex", name: "Alex" } } });
    expect(html.replace(/<style.*?<\/style>|<[^>]+>/g, "")).toContain("In the profile Alex · Streaming to");
    expect(html).toContain("Alex</dd>");
  });

  it.each([null, undefined])("is not mentioned without one (%s)", (profile) => {
    expect(render({ ...snapshot, session: { ...snapshot.session!, profile } })).not.toMatch(/profile/i);
  });

  it("is being chosen, and no game runs yet", () => {
    const session = { ...snapshot.session!, foreground_application: null, choosing_profile: true };
    const text = (html: string) => html.replace(/<style.*?<\/style>|<[^>]+>/g, "");
    const html = render({ ...snapshot, session });
    expect(html).toMatch(/<h5[^>]*>Choosing a profile<\/h5>/);
    expect(text(html)).toContain("For Steam · Streaming to");
    expect(html).toContain("Choosing a profile</dd>");
    // The chosen one starts it.
    const starting = render({ ...snapshot, session: { ...session, profile: { id: "alex", name: "Alex" } } });
    expect(starting).toMatch(/<h5[^>]*>Choosing a profile<\/h5>/);
    expect(starting).not.toContain("In the profile");
    // Nothing keeps running for a client that left.
    const left = text(render({ ...snapshot, phase: "client_disconnected", session }));
    expect(left).toContain("The session ends in a moment");
    expect(left).not.toContain("keeps running");
    expect(render({ ...snapshot, session: { ...session, choosing_profile: undefined } })).toMatch(/<h5[^>]*>Steam<\/h5>/);
  });
});

describe("Steam game state", () => {
  const snapshot: SessionSnapshot = { ...fixture, phase: "streaming" };

  it.each([
    ["launching", "Launching"],
    ["updating", "Updating"],
    ["running", "Running"],
    ["exited", "Exited (Steam still open)"],
  ] as const)("shows what Steam reports (%s)", (state, label) => {
    const html = render({ ...snapshot, session: { ...snapshot.session!, steam_game: { app_id: 892970, state, since_ms: 1 } } });
    expect(html).toContain("Steam game");
    expect(html).toContain(`${label} (app 892970)`);
  });

  it("omits the row for other applications", () => {
    const html = render({ ...snapshot, session: { ...snapshot.session!, steam_game: undefined } });
    expect(html).not.toContain("Steam game");
  });
});

describe("frame pacing", () => {
  const snapshot: SessionSnapshot = { ...fixture, phase: "streaming" };
  const base: StreamStats = {
    epoch: snapshot.session!.epoch,
    at_ms: 0,
    window_ms: 1000,
    frames: 116,
    fps: 116,
    key_frames: 0,
    encoded_bitrate_bps: 100_000_000,
    wire_bitrate_bps: 120_000_000,
    transport_overhead_percent: 20,
    packets: 10_000,
    failed_packets: 0,
    discarded_packets: 0,
    stale_frames_dropped: 0,
    samples_dropped: 0,
    stages: [],
    capture: null,
    findings: [],
    gpu: null,
    fec: null,
    network: null,
  };
  const capture: CaptureStats = {
    pacing: "vrr",
    source_fps: 94.5,
    interval_p50_us: 10_590,
    interval_p95_us: 10_680,
    interval_p99_us: 12_000,
    interval_max_us: 16_000,
    interval_stddev_us: 340,
    uneven_percent: 0.4,
    content_age_p50_us: 6,
    content_age_p95_us: 14,
    path: null,
  };

  function renderStats(stats: StreamStats) {
    daemon.stats = stats as never;
    try {
      return render(snapshot);
    } finally {
      daemon.stats = null;
    }
  }

  it("shows the game's frame times and VRR capture", () => {
    const html = renderStats({ ...base, capture });
    expect(html).toContain("Frame pacing");
    expect(html).toMatch(/>VRR capture</);
    expect(html).toContain("94.5 fps");
    expect(html).toContain("10.6 ms");
    expect(html).toContain("0.4 %");
  });

  it("labels fixed-refresh capture and static content", () => {
    const html = renderStats({ ...base, capture: { ...capture, pacing: "fixed", source_fps: 0 } });
    expect(html).toContain("Fixed refresh");
    expect(html).toContain("Static");
    expect(html).not.toMatch(/>VRR capture</);
  });

  it("omits the section when no frame was captured", () => {
    const html = renderStats(base);
    expect(html).toContain("Performance");
    expect(html).not.toContain("Frame pacing");
  });
});

describe("GPU", () => {
  const snapshot: SessionSnapshot = { ...fixture, phase: "streaming" };
  const base: StreamStats = {
    epoch: snapshot.session!.epoch,
    at_ms: 0,
    window_ms: 1000,
    frames: 60,
    fps: 60,
    key_frames: 0,
    encoded_bitrate_bps: 1,
    wire_bitrate_bps: 1,
    transport_overhead_percent: null,
    packets: 1,
    failed_packets: 0,
    discarded_packets: 0,
    stale_frames_dropped: 0,
    samples_dropped: 0,
    stages: [],
    capture: null,
    findings: [],
    gpu: null,
    fec: null,
    network: null,
  };
  const gpu: GpuStats = {
    driver: "amdgpu",
    source: "sysfs",
    busy_percent: 97,
    encoder_busy_percent: 41,
    core_clock_mhz: 2950,
    memory_clock_mhz: 1258,
    temperature_c: 53,
    hotspot_c: 71,
    power_w: 245,
    power_limit_w: 340,
    vram_used_bytes: 3 * 2 ** 30,
    vram_total_bytes: 16 * 2 ** 30,
    processes: [
      { role: "application", label: "Grim Dawn", engines: [{ engine: "gfx", class: "graphics", busy_percent: 84.6 }], vram_bytes: 2 * 2 ** 30 },
      { role: "pyroshine", label: "Pyroshine", engines: [], vram_bytes: 300 * 2 ** 20 },
    ],
  };

  function renderGpu(value: GpuStats | null) {
    daemon.stats = { ...base, gpu: value } as never;
    try {
      return render(snapshot);
    } finally {
      daemon.stats = null;
    }
  }

  it("shows the sensors and GPU time per process", () => {
    const html = renderGpu(gpu);
    expect(html).toContain("GPU busy");
    expect(html).toContain("97 %");
    expect(html).toContain("core 2950 MHz");
    expect(html).toContain("hotspot 71 °C");
    expect(html).toContain("limit 340 W");
    expect(html).toContain("of 16.0 GiB");
    expect(html).toContain("Graphics (gfx)");
    expect(html).toContain("85 %");
    expect(html).toContain("Grim Dawn");
    expect(html).toContain("No recent sample");
  });

  it("shows only the sensors a driver reports, and nothing without any", () => {
    const sparse: GpuStats = {
      ...gpu,
      driver: "i915",
      busy_percent: null,
      encoder_busy_percent: null,
      temperature_c: null,
      hotspot_c: null,
      power_w: null,
      vram_used_bytes: null,
      core_clock_mhz: 1650,
      processes: [],
    };
    const html = renderGpu(sparse);
    expect(html).toContain("1650 MHz");
    expect(html).not.toContain("GPU busy");
    expect(html).not.toContain("Temperature");
    expect(renderGpu(null)).not.toContain("Video encoder");
  });
});

describe("audio stream", () => {
  const snapshot: SessionSnapshot = { ...fixture, phase: "streaming" };
  const stereo: AudioDetails = {
    channels: 2,
    channel_mask: 3,
    high_quality: false,
    opus_bitrate_bps: 256_000,
    packet_duration_ms: 5,
    encrypted: true,
    quality: "high",
    opus_streams: 1,
    opus_coupled_streams: 1,
    sample_rate_hz: 48_000,
    codec: "opus",
  };
  const withAudio = (audio: AudioDetails | null) => render({ ...snapshot, session: { ...snapshot.session!, audio } });

  it("shows the audio quality and the encoded stream", () => {
    const html = withAudio(stereo);
    expect(html).toContain(">High<");
    expect(html).toContain("256 kb/s");
    expect(html).toContain("1 stream (1 stereo)");
    expect(html).toContain("48 kHz");
    expect(html).toContain("5 ms");
    expect(html).toContain("AES-128-CBC");
  });

  it("labels the quality and the high-quality surround layout", () => {
    const html = withAudio({
      ...stereo,
      channels: 8,
      channel_mask: 0x63f,
      high_quality: true,
      opus_bitrate_bps: 1_088_000,
      packet_duration_ms: 10,
      quality: "standard",
      opus_streams: 8,
      opus_coupled_streams: 0,
    });
    expect(html).toContain(">Standard<");
    expect(html).toContain("7.1 surround · mask 0x63f");
    expect(html).toContain("High-quality surround · 8 mono streams");
    expect(html).toContain("1.1 Mb/s");
  });

  it("names lossless sound", () => {
    const html = withAudio({ ...stereo, codec: "pcm", opus_bitrate_bps: 1_536_000 });
    expect(html).toContain("Lossless (PCM)");
    expect(html).toContain("1.5 Mb/s");
    expect(html).not.toContain("Opus");
  });

  it.each([
    ["ac3", "AC-3"],
    ["eac3", "E-AC-3"],
  ] as const)("names %s and shows its wire duration", (codec, label) => {
    const html = withAudio({ ...stereo, codec, opus_bitrate_bps: 384_000, packet_duration_ms: 32 });
    expect(html).toContain(`>${label}<`);
    expect(html).toContain("384 kb/s");
    expect(html).toContain("32 ms");
    expect(html).not.toContain("Opus");
  });

  it("names the requested layout while negotiating", () => {
    expect(withAudio(null)).toContain("Negotiating stereo…");
  });
});

describe("diagnosis and capture path", () => {
  const snapshot: SessionSnapshot = { ...fixture, phase: "streaming" };
  const capture: CaptureStats = {
    pacing: "fixed",
    source_fps: 60,
    interval_p50_us: 16_667,
    interval_p95_us: 17_000,
    interval_p99_us: 17_000,
    interval_max_us: 17_500,
    interval_stddev_us: 100,
    uneven_percent: 0,
    content_age_p50_us: 900,
    content_age_p95_us: 1_400,
    path: null,
  };
  const stats = (extra: Partial<StreamStats>): StreamStats => ({
    epoch: snapshot.session!.epoch,
    at_ms: 0,
    window_ms: 1000,
    frames: 60,
    fps: 60,
    key_frames: 0,
    encoded_bitrate_bps: 40_000_000,
    wire_bitrate_bps: 44_000_000,
    transport_overhead_percent: 10,
    packets: 4_000,
    failed_packets: 0,
    discarded_packets: 0,
    stale_frames_dropped: 0,
    samples_dropped: 0,
    stages: [],
    capture: null,
    findings: [],
    gpu: null,
    fec: null,
    network: null,
    ...extra,
  });

  function renderStats(value: StreamStats) {
    daemon.stats = value as never;
    try {
      return render(snapshot);
    } finally {
      daemon.stats = null;
    }
  }

  it("lists the daemon's findings with their hints", () => {
    const html = renderStats(
      stats({
        findings: [
          {
            id: "encoder_bound",
            severity: "warning",
            title: "The encoder cannot keep up with 60 fps",
            detail: "Encoding takes 22.0 ms per frame.",
            hint: "Lower the resolution in the client.",
          },
        ],
      }),
    );
    expect(html).toContain("Diagnosis");
    expect(html).toContain("The encoder cannot keep up with 60 fps");
    expect(html).toContain("Lower the resolution in the client.");
  });

  it("hides informational findings when the preference is off, but keeps warnings", () => {
    const findings = stats({
      findings: [
        { id: "encoder_bound", severity: "warning", title: "The encoder cannot keep up", detail: "Slow.", hint: null },
        { id: "game_bound", severity: "info", title: "The game renders 45 fps", detail: "Limited.", hint: null },
      ],
    });
    const onlyInfo = stats({
      findings: [{ id: "composited", severity: "info", title: "Frames are composited", detail: "90 %.", hint: null }],
    });
    expect(renderStats(findings)).toContain("The game renders 45 fps");
    setPreference("infoFindings", false);
    try {
      const html = renderStats(findings);
      expect(html).toContain("The encoder cannot keep up");
      expect(html).not.toContain("The game renders 45 fps");
      expect(html).toContain("1 informational finding is hidden");
      const quiet = renderStats(onlyInfo);
      expect(quiet).not.toContain("Frames are composited");
      expect(quiet).toContain("No warnings.");
      expect(quiet).not.toContain("No problems on the host");
    } finally {
      setPreference("infoFindings", true);
    }
  });

  it("says when nothing on the host limits the stream", () => {
    expect(renderStats(stats({}))).toContain("No problems on the host");
  });

  it("names the capture path and the main reason frames are composited", () => {
    const html = renderStats(
      stats({
        capture: {
          ...capture,
          path: {
            current: "mixed",
            direct_frames: 10,
            direct_late_frames: 0,
            composited_frames: 50,
            composition_reasons: [{ id: "steam_overlay", label: "The Steam overlay is open", hint: null, frames: 50 }],
          },
        },
      }),
    );
    expect(html).toContain("Capture path");
    expect(html).toMatch(/>Mixed</);
    expect(html).toContain("83 % composited: the Steam overlay is open.");
    const direct = renderStats(
      stats({
        capture: {
          ...capture,
          path: { current: "direct", direct_frames: 60, direct_late_frames: 0, composited_frames: 0, composition_reasons: [] },
        },
      }),
    );
    expect(direct).toContain("Direct export");
    expect(direct).toContain("The game&#x27;s own buffer goes straight to the encoder.");
  });

  const video: NonNullable<SessionSnapshot["session"]>["video"] = {
    codec: "hevc",
    codec_label: "HEVC",
    chroma: "4:2:0",
    bit_depth: 10,
    dynamic_range: "HDR10",
    transfer: "PQ",
    primaries: "BT.2020",
    matrix: "BT.2020 NCL",
    range: "limited",
    width: 2880,
    height: 1920,
    fps: 120,
    bitrate_bps: 80_000_000,
    packet_size: 1392,
    encrypted: true,
    minimum_fec_packets: 2,
    max_reference_frames: 1,
    encoder: { backend: "vulkan_video", backend_label: "Vulkan Video", gpu: "Intel Arc B390" },
    transport: null,
  };

  it("shows the encoder backend and GPU", () => {
    const html = render({ ...snapshot, session: { ...snapshot.session!, video } });
    expect(html).toContain("Vulkan Video on Intel Arc B390");
  });

  it("shows the effective Auto HDR processing beside dynamic range only for live HDR", () => {
    const hdr = { ...snapshot, session: { ...snapshot.session!, video } };
    try {
      daemon.stats = stats({ auto_hdr: "vulkan_itm" }) as never;
      const active = render(hdr);
      expect(active).toMatch(/Dynamic range<\/dt>.*Auto HDR<\/dt>.*Active · Vulkan ITM<\/dd>/);
      expect(render({ ...hdr, session: { ...hdr.session, video: { ...video, dynamic_range: "SDR" } } })).not.toContain("Auto HDR");
      expect(render({ ...hdr, phase: "reconnecting" })).not.toContain("Auto HDR");

      daemon.stats = stats({ auto_hdr: "true_hdr" }) as never;
      expect(render(hdr)).toContain("Active · NVIDIA TrueHDR");
      daemon.stats = stats({ auto_hdr: "inactive" }) as never;
      expect(render(hdr)).toMatch(/Auto HDR<\/dt>.*Inactive<\/dd>/);
      daemon.stats = stats({ auto_hdr: "true_hdr", epoch: hdr.session.epoch + 1 }) as never;
      expect(render(hdr)).not.toContain("Auto HDR");
      daemon.stats = stats({}) as never;
      expect(render(hdr)).not.toContain("Auto HDR");
    } finally {
      daemon.stats = null;
    }
  });
});

describe("last stop", () => {
  it("explains an unexpected stop with its cause and what to do", () => {
    const html = render({
      phase: "idle",
      session: null,
      last_stop: {
        epoch: 3,
        reason: "application_stopped",
        message: "The application exited.",
        unexpected: true,
        completed: true,
        at_ms: 0,
        detail: "Steam crashed (SIGSEGV, core dumped), 4 s after launch.",
        hint: "Read its output with: `journalctl --user -u moonshine-session.service -e`",
      },
    });
    expect(html).toContain("Steam crashed (SIGSEGV, core dumped), 4 s after launch.");
    expect(html).not.toContain("The application exited.");
    expect(html).toMatch(/<code[^>]*>journalctl --user -u moonshine-session.service -e<\/code>/);
  });
});

describe("capture mode display", () => {
  const snapshot: SessionSnapshot = { ...fixture, phase: "streaming" };

  it("names Desktop Mode, the captured output and how input reaches the desktop", () => {
    const html = render({
      ...snapshot,
      session: {
        ...snapshot.session!,
        capture: {
          mode: "desktop",
          mode_label: "Desktop Mode",
          backend: "desktop",
          render_node: "/dev/dri/renderD128",
          dynamic_range: "SDR",
          output: { width: 2560, height: 1440, refresh_millihertz: 144000 },
          desktop: "gnome",
          current_desktop: "ubuntu:GNOME",
          input: "none",
          consent: "restored",
        },
      },
    });
    expect(html).toContain("Desktop Mode");
    expect(html).toContain("2560 × 1440 @ 144 Hz");
    expect(html).toContain("ubuntu:GNOME");
    expect(html).toContain("View-only");
    expect(html).toContain("Saved permission offered");
    expect(html).toContain("XDG Desktop Portal");
  });

  it("shows Game Mode without desktop rows, and nothing before capture runs", () => {
    const game = render({
      ...snapshot,
      session: {
        ...snapshot.session!,
        capture: {
          mode: "game",
          mode_label: "Game Mode",
          backend: "isolated",
          render_node: "/dev/dri/renderD128",
          dynamic_range: "HDR",
          output: null,
          desktop: null,
          current_desktop: null,
          input: null,
          consent: null,
        },
      },
    });
    expect(game).toContain("Game Mode");
    expect(game).not.toContain("Captured output");
    expect(game).toContain("Isolated compositor");
    expect(render(snapshot)).not.toContain("Capture backend");
  });
});

describe("live graphs", () => {
  const point = (epoch: number, extra: Partial<StreamStats> = {}): StreamStats => ({
    epoch,
    at_ms: 0,
    window_ms: 1000,
    frames: 60,
    fps: 60,
    key_frames: 1,
    encoded_bitrate_bps: 20_000_000,
    wire_bitrate_bps: 24_000_000,
    transport_overhead_percent: 20,
    packets: 2_000,
    failed_packets: 0,
    discarded_packets: 0,
    stale_frames_dropped: 0,
    samples_dropped: 0,
    stages: [
      { id: "encode", label: "Encode", avg_us: 2_000, p50_us: 2_000, p95_us: 2_400, max_us: 2_600 },
      { id: "total", label: "Total pipeline", avg_us: 2_500, p50_us: 2_500, p95_us: 2_900, max_us: 3_100 },
    ],
    capture: null,
    findings: [],
    gpu: null,
    fec: null,
    network: null,
    ...extra,
  });

  function renderHistory(phase: SessionSnapshot["phase"], history: StreamStats[]) {
    const snapshot: SessionSnapshot = phase === "idle" ? { ...fixture, phase, session: null } : { ...fixture, phase };
    (daemon as { history: StreamStats[] }).history = history;
    try {
      return render(snapshot);
    } finally {
      (daemon as { history: StreamStats[] }).history = [];
    }
  }

  it("draws the stream's graphs with their latest readings", () => {
    const epoch = fixture.session!.epoch;
    const html = renderHistory("streaming", [point(epoch), point(epoch, { fps: 59 })]);
    expect(html).toContain("Live graphs");
    expect(html).toContain("Frame latency");
    expect(html).toContain("2.50 ms");
    expect(html).toContain("24.0 Mb/s");
    expect(html).toContain("59 fps");
    expect(html).toContain("Follow");
    // Legend entries use the server's stage names, as the stage table does.
    expect(html).toContain("Encode");
    // No GPU readings, no GPU graph.
    expect(html).not.toContain("Video encoder");
  });

  it("keeps the last stream's graphs once the session ends", () => {
    const html = renderHistory("idle", [point(1)]);
    expect(html).toContain("Last stream");
    expect(html).not.toContain("Follow");
  });

  it("shows no graphs before any stream", () => {
    expect(renderHistory("idle", [])).not.toContain("Frame latency");
  });
});
