import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { FecStats, HistoryEntry, TimelinePoint } from "../api/types";
import { timelineWindows } from "../components/LiveCharts";
import { SessionDetail } from "./History";

const fec = (percent: number, lost: number): FecStats => ({
  percent_avg: percent,
  percent_min: percent,
  percent_max: percent,
  requested_percent_max: percent,
  data_shards: 700,
  parity_shards: Math.round((700 * percent) / 100),
  client_reports: lost,
  client_missing_packets: lost * 16,
  client_recovered_blocks: 0,
  client_unrecoverable_blocks: lost,
  client_worst_block_loss_percent: 0,
  client_block_data_packets: 0,
});

const point = (second: number, percent: number, lost: number): TimelinePoint => ({
  at_ms: 1_000 + second * 1000,
  span_ms: 1000,
  windows: 1,
  frames: 120,
  fps: 120,
  fps_min: 120,
  source_fps: 90,
  key_frames: 120,
  encoded_bitrate_bps: 1e9,
  wire_bitrate_bps: 1e9 * (1 + percent / 100),
  stage_avg_us: { encode: 1100, send: 4800, total: 7200 },
  latency_p95_us: 8100,
  latency_max_us: 9300,
  stale_frames_dropped: 0,
  failed_packets: 0,
  discarded_packets: 0,
  composited_frames: 0,
  fec: fec(percent, lost),
  network: null,
  gpu_busy_percent: 80,
  encoder_busy_percent: null,
  gpu_temperature_c: 60,
});

const entry: HistoryEntry = {
  id: 7,
  epoch: 3,
  application: "Steam",
  foreground_application: "UNCHARTED",
  client_address: "10.0.0.2",
  client_label: null,
  started_at_ms: 1_000,
  ended_at_ms: 61_000,
  requested: null,
  video: {
    codec: "pyrowave",
    codec_label: "PyroWave",
    chroma: "4:4:4",
    bit_depth: 8,
    hdr: false,
    width: 3840,
    height: 2160,
    fps: 120,
    bitrate_bps: 1e9,
    encoder: null,
    gpu: null,
    packet_size: 1392,
    encrypted: false,
    transport: {
      fec_mode: "auto",
      fec_percentage: 0,
      fec_min_percentage: 0,
      fec_max_percentage: 20,
      pacing: "link",
      host_link_mbps: 2500,
      client_link_mbps: 5000,
    },
  },
  audio_channels: null,
  disconnects: 1,
  reconnects: 1,
  events: [
    { at_ms: 20_000, kind: "disconnected", detail: null },
    { at_ms: 30_000, kind: "reconnected", detail: null },
    { at_ms: 30_000, kind: "video_changed", detail: "2880×1920 @ 120 fps → 3840×2160 @ 120 fps" },
  ],
  stop: null,
  performance: {
    windows: 50,
    streaming_ms: 50_000,
    frames: 6000,
    fps_avg: 120,
    fps_min: 118,
    encoded_bitrate_avg_bps: 1e9,
    wire_bitrate_avg_bps: 1.01e9,
    stale_frames_dropped: 0,
    failed_packets: 0,
    discarded_packets: 0,
    stages: [{ id: "send", label: "Socket send", avg_us: 4800, p95_max_us: 5500 }],
    gpu_busy_avg_percent: null,
    encoder_busy_avg_percent: null,
    gpu_temperature_max_c: null,
    findings: [],
    key_frames: 6000,
    source_fps_avg: 90,
    composited_percent: 0,
    samples_dropped: 0,
    fec: {
      percent_avg: 1.2,
      percent_max: 15,
      protected_ms: 6_000,
      client_reports: 1,
      client_missing_packets: 16,
      client_recovered_blocks: 0,
      client_unrecoverable_blocks: 1,
      windows_with_loss: 1,
      windows_with_unrecoverable_loss: 1,
      worst_block_loss_percent: 35,
      block_data_packets_avg: 181,
      at_max_ms: 4_000,
    },
    network: {
      rtt_avg_ms: 3.4,
      rtt_max_ms: 41,
      socket_waits: 120,
      socket_wait_ms: 1500,
      host_queue_drops: 0,
      idr_requests: 2,
      reference_invalidations: 0,
      audio_underruns: 3,
    },
  },
  server_version: "0.20.1",
  timeline: [point(1, 0, 0), point(2, 15, 1), point(3, 15, 0)],
};

describe("session detail", () => {
  it("shows the transport, FEC, client loss and the session's graphs", () => {
    const html = renderToStaticMarkup(<SessionDetail entry={entry} />);
    expect(html).toContain("Automatic: starts at 0 %, between 0 and 20 %");
    expect(html).toContain("At the wired link&#x27;s burst share (host 2.5 Gb/s, client 5 Gb/s)");
    expect(html).toContain("1.2 % average · up to 15 %");
    expect(html).toContain("16 missing packets in 1 s · 0 blocks repaired · 1 lost (in 1 s)");
    expect(html).toContain("Stream changed: 2880×1920 @ 120 fps → 3840×2160 @ 120 fps");
    expect(html).toContain("0.20.1");
    expect(html).toContain("Session graphs");
    expect(html).toContain("FEC and client loss");
    expect(html).toContain("at its maximum for 0:04");
    expect(html).toContain("35 % of one block of 181 data packets, against up to 15 % parity");
    expect(html).toContain("3.4 ms average · 41 ms highest");
    expect(html).toContain("0 packets dropped by the host&#x27;s queue · 120 socket waits (1.5 s)");
    expect(html).toContain("2 keyframes · 0 reference invalidations");
    expect(html).toContain("3 underruns");
  });

  it("names the profile only for a session that ran in one", () => {
    expect(renderToStaticMarkup(<SessionDetail entry={entry} />)).not.toContain("Profile");
    const html = renderToStaticMarkup(<SessionDetail entry={{ ...entry, profile: { id: "alex", name: "Alex" } }} />);
    expect(html).toContain("Profile</dt>");
    expect(html).toContain("Alex</dd>");
  });

  it("says when the client did not report its link", () => {
    const wifi = { ...entry, video: { ...entry.video!, transport: { ...entry.video!.transport!, pacing: "bitrate", client_link_mbps: null } } };
    const html = renderToStaticMarkup(<SessionDetail entry={wifi} />);
    expect(html).toContain("Spread across each frame&#x27;s bitrate window (host 2.5 Gb/s); the client reported no wired link (Wi-Fi or an older client)");
  });

  it("says that the client measured the pace", () => {
    const measured = { ...entry, video: { ...entry.video!, transport: { ...entry.video!.transport!, pacing: "measured", client_link_mbps: null } } };
    const html = renderToStaticMarkup(<SessionDetail entry={measured} />);
    expect(html).toContain("At the pace that the client&#x27;s network test found (host 2.5 Gb/s)");
  });

  it("has no graphs for a session recorded before timelines were kept", () => {
    const html = renderToStaticMarkup(<SessionDetail entry={{ ...entry, timeline: undefined }} />);
    expect(html).not.toContain("Session graphs");
    expect(html).toContain("Client loss");
  });

  it("turns a timeline into statistics windows the live graphs draw", () => {
    const windows = timelineWindows(entry.timeline!, new Map([["send", "Socket send"]]));
    expect(windows).toHaveLength(3);
    const total = windows[1].stages.find((stage) => stage.id === "total")!;
    expect([total.avg_us, total.p95_us, total.max_us]).toEqual([7200, 8100, 9300]);
    expect(windows[1].stages.find((stage) => stage.id === "send")!.label).toBe("Socket send");
    expect(windows[1].fec?.client_unrecoverable_blocks).toBe(1);
    expect(windows[1].window_ms).toBe(1000);
    expect(windows[1].capture?.source_fps).toBe(90);
  });
});
