import { Fragment, useRef, useState } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Card from "@mui/material/Card";
import CardContent from "@mui/material/CardContent";
import Chip from "@mui/material/Chip";
import LinearProgress from "@mui/material/LinearProgress";
import Stack from "@mui/material/Stack";
import Table from "@mui/material/Table";
import TableBody from "@mui/material/TableBody";
import TableCell from "@mui/material/TableCell";
import TableHead from "@mui/material/TableHead";
import TableRow from "@mui/material/TableRow";
import Typography from "@mui/material/Typography";
import StopCircleOutlined from "@mui/icons-material/StopCircleOutlined";
import AddLink from "@mui/icons-material/AddLink";
import PlayArrowRounded from "@mui/icons-material/PlayArrowRounded";
import CheckCircleOutlined from "@mui/icons-material/CheckCircleOutlined";
import InfoOutlined from "@mui/icons-material/InfoOutlined";
import WarningAmber from "@mui/icons-material/WarningAmber";
import { api, errorMessage } from "../api/client";
import type { AudioDetails, AutoHdrStatus, CapturePathStats, CaptureStats, Profile, Finding, GpuEngineStats, GpuStats, SessionDetails, SessionPhase, SteamGameState, StreamStats } from "../api/types";
import { ConfirmDialog, Facts, Hint, PageHeader, StatusDot, phaseColors, phaseLabels } from "../components/common";
import { LiveCharts, STAGES, stageColor, type ChartTargets } from "../components/LiveCharts";
import { fecPolicy, pacingDescription } from "../util/transport";
import { ProfileBadge } from "../components/ProfileParts";
import { CHOOSING, profileLabel, faceOf } from "../state/profiles";
import { useDaemon, useNow } from "../state/daemon";
import { usePreferences } from "../state/preferences";
import { DesktopRecoveryNotice } from "./DesktopMode";
import { bitrate, bytes, channels, duration, micros, percent } from "../util/format";

const headlines: Record<SessionPhase, string> = {
  idle: "Ready to stream",
  starting: "Starting the session…",
  streaming: "Streaming",
  client_disconnected: "Session running",
  reconnecting: "Client reconnecting…",
  stopping: "Ending the session…",
  error: "The session didn't stop cleanly",
};

function formatChips(session: SessionDetails, stats: StreamStats | null): string[] {
  const video = session.video;
  if (!video) return [];
  const chips = [video.codec_label, video.dynamic_range === "SDR" ? "SDR" : "HDR", video.chroma, `${video.bit_depth}-bit`];
  if (video.encrypted) chips.push("Encrypted");
  if (stats?.epoch === session.epoch && stats.capture?.pacing === "vrr") chips.push("VRR capture");
  return chips;
}

// Steam's own progress, read from its logs (moonshine-core session/steam_game.rs).
const steamGameStates: Record<SteamGameState, string> = {
  launching: "Launching",
  updating: "Updating",
  running: "Running",
  exited: "Exited (Steam still open)",
};

const pacingLabels: Record<CaptureStats["pacing"], string> = {
  vrr: "VRR capture",
  fixed: "Fixed refresh",
  mixed: "Changing",
};

const pathLabels: Record<CapturePathStats["current"], string> = {
  direct: "Direct export",
  direct_late: "Direct export + overlay",
  composited: "Composited",
  mixed: "Mixed",
};

/// What the capture path means for the operator, with the main reason for composition.
function pathDetail(path: CapturePathStats): string {
  const reason = path.composition_reasons[0];
  switch (path.current) {
    case "direct":
      return "The game's own buffer goes straight to the encoder.";
    case "direct_late":
      return "Direct export; the encoder draws the cursor or a notification.";
    case "composited":
      return reason ? `${reason.label}.` : "The compositor renders every frame first.";
    case "mixed": {
      const total = path.direct_frames + path.direct_late_frames + path.composited_frames;
      const share = total ? Math.round((path.composited_frames * 100) / total) : 0;
      return reason ? `${share} % composited: ${reason.label.charAt(0).toLowerCase()}${reason.label.slice(1)}.` : `${share} % composited.`;
    }
  }
}

function FindingRow({ finding }: { finding: Finding }) {
  const warning = finding.severity === "warning";
  return (
    <Stack direction="row" sx={{ gap: 1.5, alignItems: "flex-start" }}>
      {warning ? <WarningAmber color="warning" fontSize="small" sx={{ mt: 0.25 }} /> : <InfoOutlined color="info" fontSize="small" sx={{ mt: 0.25 }} />}
      <Box sx={{ minWidth: 0 }}>
        <Typography variant="body2" sx={{ fontWeight: 600 }}>
          {finding.title}
        </Typography>
        <Typography variant="body2">{finding.detail}</Typography>
        {finding.hint && <Hint text={finding.hint} />}
      </Box>
    </Stack>
  );
}

/// The daemon's reading of the latest window: what limits the stream on the host.
/// Informational findings can be hidden under Settings → History & logs.
function Diagnosis({ findings: all }: { findings: Finding[] }) {
  const { infoFindings } = usePreferences();
  const findings = infoFindings ? all : all.filter((finding) => finding.severity === "warning");
  const hidden = all.length - findings.length;
  return (
    <Card sx={{ mb: 3 }} aria-label="Diagnosis">
      <CardContent>
        <Typography variant="h6" sx={{ mb: 1.5 }}>
          Diagnosis
        </Typography>
        {findings.length === 0 ? (
          <Stack direction="row" sx={{ gap: 1.5, alignItems: "center" }}>
            <CheckCircleOutlined color="success" fontSize="small" />
            <Typography variant="body2" color="text.secondary">
              {hidden > 0
                ? "No warnings."
                : "No problems on the host. Network or client issues don't show up here."}
            </Typography>
          </Stack>
        ) : (
          <Stack sx={{ gap: 2 }}>
            {findings.map((finding) => (
              <FindingRow key={finding.id} finding={finding} />
            ))}
          </Stack>
        )}
        {hidden > 0 && (
          <Typography variant="caption" color="text.secondary" component="p" sx={{ mt: 1.5 }}>
            {hidden} informational {hidden === 1 ? "finding is" : "findings are"} hidden; show them under Settings → History & logs.
          </Typography>
        )}
      </CardContent>
    </Card>
  );
}

/// A row of labelled values, as on Moonshine's Stream panel.
function FactStrip({ items }: { items: [string, string][] }) {
  return (
    <Box
      component="dl"
      sx={{ display: "grid", gridTemplateColumns: "repeat(auto-fit, minmax(130px, 1fr))", gap: "12px 20px", m: 0 }}
    >
      {items.map(([label, value]) => (
        <Box key={label} sx={{ minWidth: 0 }}>
          <Typography component="dt" variant="overline" color="text.secondary" sx={{ display: "block", lineHeight: 1.4 }}>
            {label}
          </Typography>
          <Typography component="dd" sx={{ m: 0, fontWeight: 500, fontVariantNumeric: "tabular-nums", overflowWrap: "anywhere" }}>
            {value}
          </Typography>
        </Box>
      ))}
    </Box>
  );
}

function Hero({ onEnd, navigate }: { onEnd: () => void; navigate: (to: string) => void }) {
  const daemon = useDaemon();
  const now = useNow();
  const phase = daemon.session?.phase ?? "idle";
  const session = daemon.session?.session;
  const canEnd = phase === "streaming" || phase === "starting" || phase === "reconnecting" || phase === "client_disconnected";
  const busy = phase === "starting" || phase === "reconnecting" || phase === "stopping";
  const live = phase === "streaming";
  const video = session?.video;
  const mode = video
    ? `${video.width} × ${video.height} @ ${video.fps} Hz`
    : session
      ? `${session.requested.width} × ${session.requested.height} @ ${session.requested.refresh_rate} Hz`
      : null;
  const choosing = session?.choosing_profile ?? false;
  const title = choosing ? CHOOSING : session ? (session.foreground_application?.title ?? session.application.title) : headlines[phase];
  const launchedFrom = choosing
    ? `For ${session!.application.title}`
    : session && session.foreground_application && session.foreground_application.title !== session.application.title
      ? `Started from ${session.application.title}`
      : null;
  const profile = !choosing && session?.profile && profileLabel(session.profile, daemon.profiles?.profiles);
  const chips = session ? formatChips(session, daemon.stats).filter((chip) => chip === "Encrypted" || chip === "VRR capture") : [];

  return (
    <Card
      sx={{
        mb: 3,
        position: "relative",
        borderColor: live ? "success.main" : phase === "client_disconnected" ? "warning.main" : "divider",
        // The phase's color as a thin band down the left edge.
        "&::before": {
          content: '""',
          position: "absolute",
          inset: "0 auto 0 0",
          width: 4,
          bgcolor: session ? phaseColors[phase] : "primary.main",
        },
      }}
    >
      {busy && <LinearProgress sx={{ position: "absolute", top: 0, left: 0, right: 0, height: 3 }} />}
      <CardContent sx={{ p: { xs: 2.5, md: 3 }, pl: { xs: 3, md: 3.5 }, display: "grid", gap: 2.5 }}>
        <Stack direction="row" sx={{ gap: 2, justifyContent: "space-between", alignItems: "flex-start", flexWrap: "wrap" }}>
          <Box sx={{ minWidth: 0, flex: "1 1 320px" }}>
            <Stack direction="row" sx={{ alignItems: "center", gap: 1.25, mb: 1 }}>
              <StatusDot phase={phase} />
              <Typography variant="overline" sx={{ color: "text.secondary", lineHeight: 1 }}>
                {phaseLabels[phase]}
              </Typography>
              {chips.map((chip) => (
                <Chip key={chip} label={chip} size="small" color={chip === "VRR capture" ? "success" : "default"} />
              ))}
            </Stack>
            <Typography variant="h5" sx={{ overflowWrap: "anywhere" }}>
              {title}
            </Typography>
            <Typography color="text.secondary" sx={{ mt: 0.5 }}>
              {session
                ? [
                    launchedFrom,
                    profile && (
                      <Box component="span" sx={{ display: "inline-flex", alignItems: "center", gap: 0.75, verticalAlign: "bottom" }}>
                        <ProfileBadge profile={faceOf(session.profile!.id, daemon.profiles)} size={20} />
                        <span>In the profile {profile}</span>
                      </Box>
                    ),
                    `Streaming to ${session.client_address}`,
                  ]
                    .filter(Boolean)
                    .map((part, index) => (
                      <Fragment key={index}>
                        {index > 0 && " · "}
                        {part}
                      </Fragment>
                    ))
                : daemon.server
                  ? `Clients on your network can find “${daemon.server.name}” and start streaming.`
                  : null}
            </Typography>
          </Box>
          <Stack direction="row" sx={{ gap: 1, flexWrap: "wrap" }}>
            {canEnd && (
              <Button variant="contained" color="error" startIcon={<StopCircleOutlined />} onClick={onEnd}>
                End session
              </Button>
            )}
            {!session && (
              <>
                <Button variant="contained" startIcon={<PlayArrowRounded />} onClick={() => navigate("play")}>
                  Play in this browser
                </Button>
                <Button variant="outlined" startIcon={<AddLink />} onClick={() => navigate("clients")}>
                  Pair a client
                </Button>
              </>
            )}
          </Stack>
        </Stack>

        {session && (
          <FactStrip
            items={[
              ["Mode", mode ?? "—"],
              ["Video", video ? `${video.codec_label} · ${video.dynamic_range === "SDR" ? "SDR" : "HDR"} · ${video.chroma} · ${video.bit_depth}-bit` : "Negotiating…"],
              ["Target bitrate", video ? bitrate(video.bitrate_bps) : "—"],
              ["Live bitrate", live ? bitrate(daemon.stats?.wire_bitrate_bps) : "paused"],
              ["Audio", channels(session.audio?.channels ?? session.requested.audio_channels)],
              ["Duration", duration(now - session.started_at_ms)],
            ]}
          />
        )}
        {phase === "client_disconnected" && session && (
          <Alert severity="warning" variant="outlined">
            Client disconnected. {choosing ? "The session ends in a moment if it doesn't reconnect." : session.capture?.mode === "desktop" ? "Displays and audio switch back if it doesn't reconnect in time." : `${session.application.title} keeps running until you end the session or the client reconnects.`}
          </Alert>
        )}
        {phase === "reconnecting" && (
          <Alert severity="info" variant="outlined">
            The client is resuming the session.
          </Alert>
        )}
      </CardContent>
    </Card>
  );
}

/// One reading: a label, the value, and what it means.
function Tile({ label, value, detail }: { label: string; value: string; detail?: string }) {
  return (
    <Box sx={{ flex: "1 1 180px", minWidth: 160, border: 1, borderColor: "divider", borderRadius: "3px", bgcolor: "background.paper", px: 2, py: 1.5 }}>
      <Typography variant="overline" color="text.secondary" sx={{ display: "block", lineHeight: 1.4 }}>
        {label}
      </Typography>
      <Typography sx={{ fontSize: 20, fontWeight: 600, fontVariantNumeric: "tabular-nums", my: 0.25 }}>{value}</Typography>
      {detail && (
        <Typography variant="caption" color="text.secondary" sx={{ display: "block" }}>
          {detail}
        </Typography>
      )}
    </Box>
  );
}

function Performance({ stats }: { stats: StreamStats }) {
  const slowest = Math.max(1, ...stats.stages.filter((stage) => stage.id !== "total").map((stage) => stage.p95_us));
  const known = new Set(STAGES.map((stage) => stage.id));
  return (
    <Box sx={{ mb: 3 }}>
      <Typography variant="h6" component="h2" sx={{ mb: 1.5 }}>
        Performance
      </Typography>
      <Stack direction="row" sx={{ gap: 1.5, flexWrap: "wrap", mb: 2 }}>
        <Tile
          label="Frame rate"
          value={`${stats.fps.toFixed(1)} fps`}
          detail={stats.stale_frames_dropped > 0 ? `${stats.stale_frames_dropped} stale frames skipped` : "frames sent per second"}
        />
        <Tile label="Encoded bitrate" value={bitrate(stats.encoded_bitrate_bps)} detail={`Wire ${bitrate(stats.wire_bitrate_bps)}`} />
        <Tile
          label="Transport overhead"
          value={stats.transport_overhead_percent == null ? "—" : `${stats.transport_overhead_percent.toFixed(1)} %`}
          detail={`${Math.round(stats.packets / (stats.window_ms / 1000)).toLocaleString()} packets/s${
            stats.failed_packets ? ` · ${stats.failed_packets} failed` : ""
          }`}
        />
      </Stack>
      <Card>
        <Table size="small" aria-label="Pipeline stages">
          <TableHead>
            <TableRow>
              <TableCell>Stage</TableCell>
              <TableCell align="right">Average</TableCell>
              <TableCell align="right">Median</TableCell>
              <TableCell align="right">p95</TableCell>
              <TableCell align="right">Max</TableCell>
              <TableCell sx={{ width: "28%" }} />
            </TableRow>
          </TableHead>
          <TableBody>
            {stats.stages.map((stage) => {
              const total = stage.id === "total";
              const color = known.has(stage.id) ? stageColor(stage.id) : "var(--mui-palette-text-secondary)";
              return (
                <TableRow key={stage.id} sx={total ? { "& td": { fontWeight: 600 } } : undefined}>
                  <TableCell>
                    <Stack direction="row" sx={{ alignItems: "center", gap: 1 }}>
                      {!total && <Box component="i" sx={{ width: 10, height: 10, borderRadius: "2px", bgcolor: color, flex: "none" }} />}
                      {stage.label}
                    </Stack>
                  </TableCell>
                  <TableCell align="right" sx={{ fontVariantNumeric: "tabular-nums" }}>
                    {micros(stage.avg_us)}
                  </TableCell>
                  <TableCell align="right" sx={{ fontVariantNumeric: "tabular-nums" }}>
                    {micros(stage.p50_us)}
                  </TableCell>
                  <TableCell align="right" sx={{ fontVariantNumeric: "tabular-nums" }}>
                    {micros(stage.p95_us)}
                  </TableCell>
                  <TableCell align="right" sx={{ fontVariantNumeric: "tabular-nums" }}>
                    {micros(stage.max_us)}
                  </TableCell>
                  <TableCell>
                    {!total && (
                      <Box
                        role="meter"
                        aria-label={`${stage.label} share`}
                        aria-valuenow={Math.round((stage.p95_us / slowest) * 100)}
                        sx={{ height: 6, bgcolor: "background.raised", clipPath: "inset(0)" }}
                      >
                        <Box sx={{ height: 1, width: `${Math.min(100, (stage.p95_us / slowest) * 100)}%`, bgcolor: color }} />
                      </Box>
                    )}
                  </TableCell>
                </TableRow>
              );
            })}
          </TableBody>
        </Table>
      </Card>
      <Typography variant="caption" color="text.secondary" sx={{ display: "block", mt: 1 }}>
        Frame timings from the video pipeline over the last second; the bars compare each stage's p95.
        {stats.samples_dropped > 0 && ` ${stats.samples_dropped} samples skipped to avoid slowing the stream.`}
      </Typography>
    </Box>
  );
}

function FramePacing({ capture, streamFps }: { capture: CaptureStats; streamFps?: number }) {
  const static_ = capture.source_fps === 0;
  return (
    <Box sx={{ mb: 3 }}>
      <Stack direction="row" sx={{ alignItems: "center", gap: 1.5, mb: 1.5 }}>
        <Typography variant="h6" component="h2">
          Frame pacing
        </Typography>
        <Chip
          label={pacingLabels[capture.pacing]}
          size="small"
          color={capture.pacing === "vrr" ? "success" : capture.pacing === "mixed" ? "warning" : "default"}
          variant="outlined"
        />
        {capture.path && (
          <Chip
            label={pathLabels[capture.path.current]}
            size="small"
            color={capture.path.current === "composited" ? "warning" : capture.path.current === "mixed" ? "default" : "success"}
            variant="outlined"
          />
        )}
      </Stack>
      <Stack direction="row" sx={{ gap: 1.5, flexWrap: "wrap", mb: 1 }}>
        <Tile
          label="Game frame rate"
          value={static_ ? "Static" : `${capture.source_fps.toFixed(1)} fps`}
          detail={streamFps ? `stream limit ${streamFps} fps` : "new frames per second"}
        />
        <Tile
          label="Frame time"
          value={static_ ? "—" : micros(capture.interval_p50_us)}
          detail={static_ ? "no new frames" : `p95 ${micros(capture.interval_p95_us)} · p99 ${micros(capture.interval_p99_us)} · max ${micros(capture.interval_max_us)}`}
        />
        <Tile
          label="Uneven frame times"
          value={static_ ? "—" : `${capture.uneven_percent.toFixed(1)} %`}
          detail={static_ ? "no new frames" : `changes over 2 ms · σ ${micros(capture.interval_stddev_us)}`}
        />
        <Tile
          label="Capture delay"
          value={micros(capture.content_age_p50_us)}
          detail={`p95 ${micros(capture.content_age_p95_us)} · new content to capture`}
        />
        {capture.path && <Tile label="Capture path" value={pathLabels[capture.path.current]} detail={pathDetail(capture.path)} />}
      </Stack>
      <Typography variant="caption" color="text.secondary" sx={{ display: "block" }}>
        {capture.pacing === "fixed"
          ? "Samples the scene on the stream's refresh clock."
          : "Captures as the game presents frames, up to the stream's frame rate."}
      </Typography>
    </Box>
  );
}

const engineLabels: Record<GpuEngineStats["class"], string> = {
  graphics: "Graphics",
  compute: "Compute",
  video_encode: "Video encode",
  video_decode: "Video decode",
  video: "Video",
  copy: "Copy",
  other: "Other",
};

function megahertz(value: number | null): string | undefined {
  return value == null ? undefined : `${Math.round(value)} MHz`;
}

/// Capture GPU readings: device sensors, then GPU time per process group.
function GpuSection({ gpu }: { gpu: GpuStats }) {
  const tiles: { label: string; value: string; detail?: string }[] = [];
  if (gpu.busy_percent != null) {
    tiles.push({
      label: "GPU busy",
      value: percent(gpu.busy_percent),
      detail: megahertz(gpu.core_clock_mhz) ? `core ${megahertz(gpu.core_clock_mhz)}` : "graphics and compute",
    });
  } else if (gpu.core_clock_mhz != null) {
    tiles.push({ label: "Core clock", value: megahertz(gpu.core_clock_mhz)!, detail: "this GPU reports no busy counter" });
  }
  if (gpu.encoder_busy_percent != null) {
    tiles.push({
      label: "Video encoder",
      value: percent(gpu.encoder_busy_percent),
      detail: "encode engine busy",
    });
  }
  if (gpu.temperature_c != null) {
    tiles.push({
      label: "Temperature",
      value: `${gpu.temperature_c.toFixed(0)} °C`,
      detail: gpu.hotspot_c != null ? `hotspot ${gpu.hotspot_c.toFixed(0)} °C` : undefined,
    });
  }
  if (gpu.power_w != null) {
    tiles.push({
      label: "Power",
      value: `${gpu.power_w.toFixed(0)} W`,
      detail: gpu.power_limit_w != null ? `limit ${gpu.power_limit_w.toFixed(0)} W` : undefined,
    });
  }
  if (gpu.vram_used_bytes != null) {
    tiles.push({
      label: "Video memory",
      value: bytes(gpu.vram_used_bytes),
      detail: gpu.vram_total_bytes != null ? `of ${bytes(gpu.vram_total_bytes)}` : undefined,
    });
  }
  const rows = gpu.processes.flatMap((group) =>
    group.engines.length === 0
      ? [{ group, engine: null as GpuEngineStats | null }]
      : group.engines.map((engine) => ({ group, engine: engine as GpuEngineStats | null })),
  );
  return (
    <Box sx={{ mb: 3 }} aria-label="GPU">
      <Stack direction="row" sx={{ alignItems: "center", gap: 1.5, mb: 1.5 }}>
        <Typography variant="h6" component="h2">
          GPU
        </Typography>
        <Chip label={gpu.driver} size="small" variant="outlined" />
      </Stack>
      {tiles.length > 0 && (
        <Stack direction="row" sx={{ gap: 1.5, flexWrap: "wrap", mb: 2 }}>
          {tiles.map((tile) => (
            <Tile key={tile.label} {...tile} />
          ))}
        </Stack>
      )}
      {rows.length > 0 && (
        <Card>
          <Table size="small" aria-label="GPU time by process">
            <TableHead>
              <TableRow>
                <TableCell>Process</TableCell>
                <TableCell>Engine</TableCell>
                <TableCell align="right">Busy</TableCell>
                <TableCell align="right">Video memory</TableCell>
                <TableCell sx={{ width: "30%" }} />
              </TableRow>
            </TableHead>
            <TableBody>
              {rows.map(({ group, engine }, index) => (
                <TableRow key={`${group.role}-${engine?.engine ?? "none"}`}>
                  <TableCell>{index === 0 || rows[index - 1].group !== group ? group.label || group.role : ""}</TableCell>
                  <TableCell>{engine ? `${engineLabels[engine.class] ?? engine.class} (${engine.engine})` : "No recent sample"}</TableCell>
                  <TableCell align="right" sx={{ fontVariantNumeric: "tabular-nums" }}>
                    {engine ? percent(engine.busy_percent) : "—"}
                  </TableCell>
                  <TableCell align="right" sx={{ fontVariantNumeric: "tabular-nums" }}>
                    {index === 0 || rows[index - 1].group !== group ? bytes(group.vram_bytes) : ""}
                  </TableCell>
                  <TableCell>
                    {engine && (
                      <LinearProgress
                        variant="determinate"
                        value={Math.min(100, engine.busy_percent)}
                        color={group.role === "application" ? "warning" : "primary"}
                        sx={{ height: 6, borderRadius: 3 }}
                        aria-label={`${group.label} ${engine.engine} busy`}
                      />
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </Card>
      )}
      <Typography variant="caption" color="text.secondary" sx={{ display: "block", mt: 1 }}>
        {gpu.source === "nvml" ? "Read through the NVIDIA driver (NVML)" : "Read from the kernel's GPU sensors and per-process DRM usage"} once
        per second. The application row covers every process the launched application started; Pyroshine's covers
        capture, composition, color conversion and encoding.
        {gpu.source === "nvml" && " The NVIDIA driver samples a process only while it is busy, so light work may show no sample."}
      </Typography>
    </Box>
  );
}

const QUALITY_LABELS: Record<AudioDetails["quality"], string> = { standard: "Standard", high: "High", maximum: "Maximum" };

function opusLayout(audio: AudioDetails): string {
  const { opus_streams: streams, opus_coupled_streams: coupled } = audio;
  if (audio.high_quality && audio.channels > 2) return `High-quality surround · ${streams} mono streams`;
  const mono = streams - coupled;
  const parts = [coupled ? `${coupled} stereo` : "", mono ? `${mono} mono` : ""].filter(Boolean);
  return `${streams} ${streams === 1 ? "stream" : "streams"} (${parts.join(" + ")})`;
}

function AudioCard({ session }: { session: SessionDetails }) {
  const audio = session.audio;
  const codecLabel = audio?.codec === "ac3" ? "AC-3" : audio?.codec === "eac3" ? "E-AC-3" : null;
  return (
    <Card sx={{ flex: "1 1 300px" }}>
      <CardContent>
        <Typography variant="h6" sx={{ mb: 2 }}>
          Audio
        </Typography>
        {audio ? (
          <Facts
            rows={[
              ["Channels", `${channels(audio.channels)} · mask 0x${audio.channel_mask.toString(16)}`],
              ...(audio.codec === "pcm"
                ? ([
                    ["Quality", "Lossless (PCM)"],
                    ["Bitrate", bitrate(audio.opus_bitrate_bps)],
                  ] as [string, string][])
                : codecLabel
                ? ([
                    ["Codec", codecLabel],
                    ["Bitrate", bitrate(audio.opus_bitrate_bps)],
                  ] as [string, string][])
                : ([
                    ["Quality", QUALITY_LABELS[audio.quality]],
                    ["Opus bitrate", bitrate(audio.opus_bitrate_bps)],
                    ["Opus layout", opusLayout(audio)],
                  ] as [string, string][])),
              ["Sample rate", `${audio.sample_rate_hz / 1000} kHz`],
              ["Packet duration", `${audio.packet_duration_ms} ms`],
              ["Encryption", audio.encrypted ? "AES-128-CBC" : "Off"],
            ]}
          />
        ) : (
          <Typography color="text.secondary">Negotiating {channels(session.requested.audio_channels).toLowerCase()}…</Typography>
        )}
      </CardContent>
    </Card>
  );
}

const inputLabels: Record<string, string> = {
  libei: "Keyboard and pointer (libei)",
  none: "View-only",
};

/** Mode and, in Desktop Mode, what of the desktop is captured and controlled. */
function captureRows(capture: SessionDetails["capture"]): [string, string][] {
  if (!capture) {
    return [];
  }
  const rows: [string, string][] = [["Mode", capture.mode_label]];
  if (capture.mode === "desktop") {
    if (capture.output) {
      const refresh = capture.output.refresh_millihertz ? ` @ ${(capture.output.refresh_millihertz / 1000).toFixed(0)} Hz` : "";
      rows.push(["Captured output", `${capture.output.width} × ${capture.output.height}${refresh}`]);
    }
    rows.push(["Desktop", capture.current_desktop || capture.desktop || "—"]);
    rows.push(["Remote input", inputLabels[capture.input ?? "none"] ?? capture.input ?? "—"]);
    rows.push(["Permission", capture.consent === "restored" ? "Saved permission offered" : "Asked on the desktop"]);
  }
  rows.push(["Captured content", capture.dynamic_range]);
  rows.push(["Capture backend", `${capture.backend === "desktop" ? "XDG Desktop Portal" : "Isolated compositor"} on ${capture.render_node}`]);
  return rows;
}

const autoHdrLabels: Record<AutoHdrStatus, string> = {
  inactive: "Inactive",
  vulkan_itm: "Active · Vulkan ITM",
  true_hdr: "Active · NVIDIA TrueHDR",
};

function StreamDetails({ session, profiles, autoHdr }: { session: SessionDetails; profiles?: Profile[]; autoHdr?: AutoHdrStatus }) {
  const video = session.video;
  const autoHdrLabel = autoHdr && video?.dynamic_range !== "SDR" ? autoHdrLabels[autoHdr] : undefined;
  // Always a wrapping row: in a column the cards' 300px flex basis becomes
  // their height, and Card's overflow: hidden clipped the facts on phones.
  return (
    <Stack direction="row" sx={{ gap: 2, flexWrap: "wrap" }}>
      <Card sx={{ flex: "1 1 300px" }}>
        <CardContent>
          <Typography variant="h6" sx={{ mb: 2 }}>
            Video
          </Typography>
          {video ? (
            <Facts
              rows={[
                ["Codec", video.codec_label],
                ["Resolution", `${video.width} × ${video.height}`],
                ["Refresh rate", `${video.fps} Hz`],
                ["Chroma", video.chroma],
                ["Bit depth", `${video.bit_depth}-bit`],
                ["Dynamic range", video.dynamic_range],
                ...(autoHdrLabel ? [["Auto HDR", autoHdrLabel] as [string, string]] : []),
                ["Color", `${video.primaries} primaries · ${video.transfer} · ${video.matrix} · ${video.range} range`],
                ...(video.encoder ? [["Encoder", `${video.encoder.backend_label} on ${video.encoder.gpu || "the capture GPU"}`] as [string, string]] : []),
                ["Target bitrate", bitrate(video.bitrate_bps)],
                ["Packet size", `${video.packet_size} bytes`],
                ["Minimum FEC", `${video.minimum_fec_packets} packets per frame`],
                ...(video.transport ? [["FEC", fecPolicy(video.transport)] as [string, string]] : []),
                ...(video.transport && pacingDescription(video.transport) ? [["Pacing", pacingDescription(video.transport)!] as [string, string]] : []),
                ["Encryption", video.encrypted ? "AES-128-GCM" : "Off"],
              ]}
            />
          ) : (
            <Typography color="text.secondary">Negotiating…</Typography>
          )}
        </CardContent>
      </Card>
      <AudioCard session={session} />
      <Card sx={{ flex: "1 1 300px" }}>
        <CardContent>
          <Typography variant="h6" sx={{ mb: 2 }}>
            Session
          </Typography>
          <Facts
            rows={[
              ...captureRows(session.capture),
              ["Foreground application", session.foreground_application?.title ?? "—"],
              ...(session.steam_game
                ? [["Steam game", `${steamGameStates[session.steam_game.state]} (app ${session.steam_game.app_id})`] as [string, string]]
                : []),
              ["Moonlight application", session.application.title],
              ["Application ID", String(session.application.id)],
              ...(session.choosing_profile
                ? [["Profile", CHOOSING] as [string, string]]
                : session.profile ? [["Profile", profileLabel(session.profile, profiles)] as [string, string]] : []),
              ["Client", session.client_address],
              ["Requested mode", `${session.requested.width} × ${session.requested.height} @ ${session.requested.refresh_rate} Hz${session.requested.hdr ? " · HDR" : ""}`],
              ["Started", new Date(session.started_at_ms).toLocaleTimeString()],
            ]}
          />
        </CardContent>
      </Card>
    </Stack>
  );
}

/// Under the stream while nothing streams, as on Moonshine's Home: the host's health at a glance
/// (the full report is on Logs) and what this server offers its clients.
function Overview({ navigate }: { navigate: (to: string) => void }) {
  const server = useDaemon().server;
  if (!server) return null;
  const checks = server.health?.checks ?? [];
  const count = (outcome: string) => checks.filter((check) => check.outcome === outcome).length;
  const open = checks.filter((check) => check.outcome !== "passed");
  const { address, https_port } = server.listeners;
  return (
    <Box sx={{ display: "grid", gridTemplateColumns: "repeat(auto-fit, minmax(min(100%, 320px), 1fr))", gap: 3, alignItems: "start" }}>
      <Card component="section" aria-labelledby="overview-health">
        <CardContent>
          <PanelTitle id="overview-health">Host health</PanelTitle>
          {checks.length === 0 ? (
            <Typography variant="body2" color="text.secondary">
              Startup checks haven't finished yet.
            </Typography>
          ) : (
            <>
              <Stack direction="row" sx={{ gap: 0.75, flexWrap: "wrap", mb: open.length ? 1.5 : 0 }}>
                <Chip size="small" color="success" label={`${count("passed")} passed`} />
                {count("warning") > 0 && <Chip size="small" color="warning" label={`${count("warning")} warning${count("warning") === 1 ? "" : "s"}`} />}
                {count("failed") > 0 && <Chip size="small" color="error" label={`${count("failed")} failed`} />}
              </Stack>
              {open.slice(0, 3).map((check) => (
                <Stack key={check.name} direction="row" sx={{ gap: 1, py: 1, borderTop: 1, borderColor: "divider", alignItems: "flex-start" }}>
                  <WarningAmber fontSize="small" color={check.outcome === "failed" ? "error" : "warning"} sx={{ mt: 0.125 }} />
                  <Box sx={{ minWidth: 0 }}>
                    <Typography variant="body2" sx={{ fontWeight: 500 }}>
                      {check.name}
                    </Typography>
                    <Typography variant="body2" color="text.secondary" sx={{ display: "-webkit-box", WebkitLineClamp: 2, WebkitBoxOrient: "vertical", overflow: "hidden" }}>
                      {check.message}
                    </Typography>
                  </Box>
                </Stack>
              ))}
            </>
          )}
          <Button size="small" variant="outlined" sx={{ mt: 1.5 }} onClick={() => navigate("logs")}>
            {open.length ? "See what to change" : "Open logs"}
          </Button>
        </CardContent>
      </Card>
      <Card component="section" aria-labelledby="overview-server">
        <CardContent>
          <PanelTitle id="overview-server">This server</PanelTitle>
          <Facts
            dense
            rows={[
              ["GPU", server.capabilities.gpu || "—"],
              [
                "Codecs",
                <Stack key="codecs" direction="row" sx={{ gap: 0.5, flexWrap: "wrap" }}>
                  {server.capabilities.codecs.map((codec) => (
                    <Chip key={codec.id} size="small" label={codec.label} />
                  ))}
                </Stack>,
              ],
              ["HDR", server.capabilities.hdr_advertised ? "Offered to clients" : "Not offered"],
              ["Address", `${address} · HTTPS ${https_port}`],
              ["Pairing", server.pairing_enabled ? "Open to new devices" : "Closed"],
            ]}
          />
        </CardContent>
      </Card>
    </Box>
  );
}

function PanelTitle({ id, children }: { id: string; children: string }) {
  return (
    <Typography id={id} component="h2" variant="overline" sx={{ display: "block", color: "text.secondary", mb: 1.5, lineHeight: 1.2 }}>
      {children}
    </Typography>
  );
}

export function DashboardPage({ navigate }: { navigate: (to: string) => void }) {
  const daemon = useDaemon();
  const [confirm, setConfirm] = useState(false);
  const [ending, setEnding] = useState(false);
  const session = daemon.session?.session;
  const lastStop = daemon.session?.last_stop;
  // The last stream's graphs keep its targets after it ends.
  const lastTargets = useRef<ChartTargets>({});
  if (session?.video) lastTargets.current = { fps: session.video.fps, bitrateBps: session.video.bitrate_bps };
  const targets = lastTargets.current;

  const end = async () => {
    setEnding(true);
    try {
      await api.endSession();
      daemon.notify("success", "Session ended.");
    } catch (error) {
      daemon.notify("error", errorMessage(error));
    } finally {
      setEnding(false);
      setConfirm(false);
    }
  };

  return (
    <>
      <PageHeader title="Home" />
      <Hero onEnd={() => setConfirm(true)} navigate={navigate} />
      <DesktopRecoveryNotice navigate={navigate} />
      {daemon.session?.phase === "idle" && lastStop?.unexpected && (
        <Alert severity="warning" sx={{ mb: 3 }}>
          The last session ended unexpectedly at {new Date(lastStop.at_ms).toLocaleTimeString()}: {lastStop.detail ?? lastStop.message}
          {lastStop.hint && <Hint text={lastStop.hint} />}
        </Alert>
      )}
      {daemon.session?.phase === "streaming" && daemon.stats && daemon.stats.epoch === session?.epoch && (
        <Diagnosis findings={daemon.stats.findings} />
      )}
      {daemon.history.length > 0 && <LiveCharts history={daemon.history} live={daemon.session?.phase === "streaming"} targets={targets} />}
      {daemon.session?.phase === "streaming" && daemon.stats && daemon.stats.epoch === session?.epoch && (
        <Performance stats={daemon.stats} />
      )}
      {daemon.session?.phase === "streaming" && daemon.stats?.capture && daemon.stats.epoch === session?.epoch && (
        <FramePacing capture={daemon.stats.capture} streamFps={session?.video?.fps} />
      )}
      {daemon.session?.phase === "streaming" && daemon.stats?.gpu && daemon.stats.epoch === session?.epoch && (
        <GpuSection gpu={daemon.stats.gpu} />
      )}
      {daemon.session?.phase === "streaming" && !daemon.stats && (
        <Typography color="text.secondary" sx={{ mb: 3 }}>
          Collecting performance statistics…
        </Typography>
      )}
      {session && (
        <StreamDetails
          session={session}
          profiles={daemon.profiles?.profiles}
          autoHdr={daemon.session?.phase === "streaming" && daemon.stats?.epoch === session.epoch ? daemon.stats.auto_hdr : undefined}
        />
      )}
      {!session && <Overview navigate={navigate} />}
      <ConfirmDialog
        open={confirm}
        title="End the session?"
        confirm={ending ? "Ending…" : "End session"}
        destructive
        busy={ending}
        onConfirm={() => void end()}
        onClose={() => setConfirm(false)}
      >
        {session?.choosing_profile ? "This disconnects the client. No game runs yet." : session?.capture?.mode === "desktop" ? "This ends Desktop Mode and switches your displays and audio back. Your apps stay open." : <>This closes <strong>{session?.application.title ?? "the application"}</strong> and disconnects the client. Unsaved progress may be lost.</>}
      </ConfirmDialog>
    </>
  );
}
