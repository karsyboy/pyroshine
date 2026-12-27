import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import ButtonBase from "@mui/material/ButtonBase";
import Card from "@mui/material/Card";
import CardContent from "@mui/material/CardContent";
import Chip from "@mui/material/Chip";
import CircularProgress from "@mui/material/CircularProgress";
import Divider from "@mui/material/Divider";
import FormControlLabel from "@mui/material/FormControlLabel";
import Stack from "@mui/material/Stack";
import Switch from "@mui/material/Switch";
import Table from "@mui/material/Table";
import TableBody from "@mui/material/TableBody";
import TableCell from "@mui/material/TableCell";
import TableHead from "@mui/material/TableHead";
import TableRow from "@mui/material/TableRow";
import Typography from "@mui/material/Typography";
import ArrowBack from "@mui/icons-material/ArrowBack";
import DeleteSweepOutlined from "@mui/icons-material/DeleteSweepOutlined";
import Refresh from "@mui/icons-material/Refresh";
import { api, errorMessage } from "../api/client";
import type { Console, HistoryEntry, HistoryPage } from "../api/types";
import { ConfirmDialog, Facts, Hint, PageHeader } from "../components/common";
import { SessionCharts, timelineWindows } from "../components/LiveCharts";
import { consoleLabel } from "../state/consoles";
import { useDaemon } from "../state/daemon";
import { withEnded, withNewest, withOlder } from "../state/history";
import { bitrate, channels, duration, micros, percent, relative } from "../util/format";
import { fecPolicy, pacingDescription } from "../util/transport";

const PAGE = 50;

function when(ms: number): string {
  return new Date(ms).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

function length(entry: HistoryEntry): string {
  return entry.ended_at_ms ? duration(entry.ended_at_ms - entry.started_at_ms) : "running";
}

function mode(entry: HistoryEntry): string | null {
  const video = entry.video;
  if (video) return `${video.width}×${video.height} @ ${video.fps} Hz`;
  const requested = entry.requested;
  return requested ? `${requested.width}×${requested.height} @ ${requested.refresh_rate} Hz` : null;
}

function client(entry: HistoryEntry): string {
  return entry.client_label ?? entry.client_address ?? "Not recorded";
}

/// The session's outcome as a chip: how it ended, highlighted when unexpected.
export function StopChip({ entry }: { entry: HistoryEntry }) {
  if (!entry.ended_at_ms) return <Chip size="small" color="success" label="Running" />;
  const stop = entry.stop;
  if (!stop) return <Chip size="small" label="Ended" />;
  return (
    <Chip
      size="small"
      variant={stop.unexpected ? "filled" : "outlined"}
      color={stop.unexpected ? "error" : "default"}
      label={stop.reason === "interrupted" ? "Interrupted" : stop.unexpected ? "Ended unexpectedly" : "Ended"}
    />
  );
}

function Row({ entry, consoles, onOpen }: { entry: HistoryEntry; consoles?: Console[]; onOpen: () => void }) {
  const now = Date.now();
  return (
    <ButtonBase onClick={onOpen} sx={{ display: "block", textAlign: "left", width: "100%", px: { xs: 2, sm: 3 }, py: 1.75 }}>
      <Stack direction={{ xs: "column", sm: "row" }} sx={{ gap: { xs: 0.75, sm: 2 }, alignItems: { sm: "center" } }}>
        <Box sx={{ flex: 1, minWidth: 0 }}>
          <Typography sx={{ fontWeight: 500 }} noWrap>
            {entry.foreground_application ?? entry.application}
            {entry.foreground_application && (
              <Typography component="span" variant="body2" color="text.secondary">
                {" "}
                · via {entry.application}
              </Typography>
            )}
          </Typography>
          <Typography variant="body2" color="text.secondary" noWrap>
            {client(entry)} · {entry.console && `${consoleLabel(entry.console, consoles)} · `}
            {relative(entry.started_at_ms, now)} · {length(entry)}
          </Typography>
        </Box>
        <Stack direction="row" sx={{ gap: 0.75, flexWrap: "wrap", alignItems: "center" }}>
          {mode(entry) && <Chip size="small" variant="outlined" label={mode(entry)} />}
          {entry.video && <Chip size="small" variant="outlined" label={entry.video.codec_label} />}
          {entry.video?.hdr && <Chip size="small" variant="outlined" label="HDR" />}
          {entry.reconnects > 0 && <Chip size="small" variant="outlined" label={`${entry.reconnects} reconnect${entry.reconnects === 1 ? "" : "s"}`} />}
          <StopChip entry={entry} />
        </Stack>
      </Stack>
    </ButtonBase>
  );
}

/// Differences from the previous session of the same application.
function Comparison({ entry, previous }: { entry: HistoryEntry; previous: HistoryEntry | undefined }) {
  const now = entry.performance;
  const then = previous?.performance;
  if (!now || !then || !previous) return null;
  const encode = (summary: typeof now) => summary.stages.find((stage) => stage.id === "encode")?.avg_us;
  const rows: [string, string, string][] = [
    ["Average frame rate", `${now.fps_avg.toFixed(1)} fps`, `${then.fps_avg.toFixed(1)} fps`],
    ["Slowest second", `${now.fps_min.toFixed(0)} fps`, `${then.fps_min.toFixed(0)} fps`],
    ["Wire bitrate", bitrate(now.wire_bitrate_avg_bps), bitrate(then.wire_bitrate_avg_bps)],
    ["Encode time (average)", micros(encode(now)), micros(encode(then))],
    ["GPU busy", percent(now.gpu_busy_avg_percent), percent(then.gpu_busy_avg_percent)],
    ...(now.network?.rtt_avg_ms != null && then.network?.rtt_avg_ms != null
      ? ([["Round trip (average)", `${now.network.rtt_avg_ms.toFixed(1)} ms`, `${then.network.rtt_avg_ms.toFixed(1)} ms`]] as [string, string, string][])
      : []),
    ...(now.fec && then.fec
      ? ([
          ["FEC (average)", `${now.fec.percent_avg.toFixed(1)} %`, `${then.fec.percent_avg.toFixed(1)} %`],
          ["Blocks lost", `${now.fec.client_unrecoverable_blocks}`, `${then.fec.client_unrecoverable_blocks}`],
        ] as [string, string, string][])
      : []),
  ];
  return (
    <Box>
      <Typography variant="subtitle2" sx={{ mb: 1 }}>
        Compared with the previous {entry.application} session ({when(previous.started_at_ms)})
      </Typography>
      <Table size="small">
        <TableHead>
          <TableRow>
            <TableCell />
            <TableCell>This session</TableCell>
            <TableCell>Previous</TableCell>
          </TableRow>
        </TableHead>
        <TableBody>
          {rows.map(([label, a, b]) => (
            <TableRow key={label}>
              <TableCell component="th" sx={{ color: "text.secondary" }}>
                {label}
              </TableCell>
              <TableCell>{a}</TableCell>
              <TableCell>{b}</TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </Box>
  );
}

/// Parity and the client's loss reports over the session, as fact rows.
function fecRows(entry: HistoryEntry): [string, string][] {
  const fec = entry.performance?.fec;
  if (!fec) return [];
  const streamed = entry.performance?.streaming_ms ?? 0;
  const protectedShare = streamed > 0 ? ` · on for ${duration(fec.protected_ms)} of ${duration(streamed)}` : "";
  const atMax = fec.at_max_ms ? ` · at its maximum for ${duration(fec.at_max_ms)}` : "";
  const loss = fec.client_missing_packets
    ? `${fec.client_missing_packets} missing packets in ${fec.windows_with_loss} s · ${fec.client_recovered_blocks} blocks repaired · ${fec.client_unrecoverable_blocks} lost${fec.client_unrecoverable_blocks ? ` (in ${fec.windows_with_unrecoverable_loss} s)` : ""}`
    : "None reported";
  const rows: [string, string][] = [
    ["FEC", `${fec.percent_avg.toFixed(1)} % average · up to ${fec.percent_max} %${protectedShare}${atMax}`],
    ["Client loss", loss],
  ];
  if (fec.client_missing_packets && fec.worst_block_loss_percent) {
    const size = fec.block_data_packets_avg ? ` of ${Math.round(fec.block_data_packets_avg)} data packets` : "";
    rows.push(["Worst burst", `${fec.worst_block_loss_percent.toFixed(0)} % of one block${size}, against up to ${fec.percent_max} % parity`]);
  }
  return rows;
}

/// The network around the stream over the session, as fact rows.
function networkRows(entry: HistoryEntry): [string, string][] {
  const network = entry.performance?.network;
  if (!network) return [];
  const ms = (value: number) => (value >= 1000 ? `${(value / 1000).toFixed(1)} s` : `${value.toFixed(0)} ms`);
  return [
    [
      "Round trip",
      network.rtt_avg_ms != null ? `${network.rtt_avg_ms.toFixed(1)} ms average · ${network.rtt_max_ms?.toFixed(0) ?? "—"} ms highest` : "Not measured",
    ],
    ["Host network", `${network.host_queue_drops} packets dropped by the host's queue · ${network.socket_waits} socket waits (${ms(network.socket_wait_ms)})`],
    ["Client requests", `${network.idr_requests} keyframes · ${network.reference_invalidations} reference invalidations`],
    ["Audio", `${network.audio_underruns} underrun${network.audio_underruns === 1 ? "" : "s"}`],
  ];
}

export function SessionDetail({ entry, previous, consoles }: { entry: HistoryEntry; previous?: HistoryEntry; consoles?: Console[] }) {
  const performance = entry.performance;
  const video = entry.video;
  const transport = video?.transport;
  const labels = new Map((performance?.stages ?? []).map((stage) => [stage.id, stage.label]));
  const timeline = entry.timeline?.length ? timelineWindows(entry.timeline, labels) : null;
  return (
    <Stack sx={{ gap: 3 }}>
      <Facts
        rows={[
          ["Application", entry.foreground_application ? `${entry.foreground_application} (launched as ${entry.application})` : entry.application],
          ["Client", entry.client_label ? `${entry.client_label} (${entry.client_address ?? "address not recorded"})` : client(entry)],
          ...(entry.console ? [["Console", consoleLabel(entry.console, consoles)] as [string, string]] : []),
          ["Started", when(entry.started_at_ms)],
          ["Ended", entry.ended_at_ms ? when(entry.ended_at_ms) : "Still running"],
          ["Length", length(entry)],
          [
            "Requested",
            entry.requested
              ? `${entry.requested.width}×${entry.requested.height} @ ${entry.requested.refresh_rate} Hz${entry.requested.hdr ? ", HDR" : ""}`
              : "—",
          ],
          [
            "Stream",
            video
              ? `${video.width}×${video.height} @ ${video.fps} fps · ${video.codec_label} ${video.chroma} ${video.bit_depth}-bit · ${video.hdr ? "HDR" : "SDR"} · ${bitrate(video.bitrate_bps)} target`
              : "Never streamed",
          ],
          ["Encoder", video?.encoder ? `${video.encoder}${video.gpu ? ` on ${video.gpu}` : ""}` : "—"],
          ...(video?.packet_size != null
            ? [["Network", `${video.packet_size}-byte packets · ${video.encrypted ? "encrypted" : "not encrypted"}`] as [string, string]]
            : []),
          ...(transport ? [["FEC policy", fecPolicy(transport)] as [string, string]] : []),
          ...(transport && pacingDescription(transport) ? [["Pacing", pacingDescription(transport)!] as [string, string]] : []),
          ["Audio", entry.audio_channels ? channels(entry.audio_channels) : "—"],
          ["Disconnects / resumes", `${entry.disconnects} / ${entry.reconnects}`],
          ...(entry.server_version ? [["Pyroshine", entry.server_version] as [string, string]] : []),
        ]}
      />

      {entry.stop && (
        <Alert severity={entry.stop.unexpected ? "error" : "info"}>
          <Typography variant="body2" sx={{ fontWeight: 500 }}>
            {entry.stop.message}
          </Typography>
          {entry.stop.detail && <Typography variant="body2">{entry.stop.detail}</Typography>}
          {entry.stop.hint && <Hint text={entry.stop.hint} />}
        </Alert>
      )}

      {entry.events.length > 0 && (
        <Box>
          <Typography variant="subtitle2" sx={{ mb: 1 }}>
            Timeline
          </Typography>
          <Stack sx={{ gap: 0.5 }}>
            {entry.events.map((event, index) => (
              <Typography key={index} variant="body2">
                <Box component="span" sx={{ color: "text.secondary", fontVariantNumeric: "tabular-nums" }}>
                  {duration(event.at_ms - entry.started_at_ms)}
                </Box>{" "}
                {event.kind === "disconnected"
                  ? "Client disconnected; the application kept running"
                  : event.kind === "reconnected"
                    ? "Client resumed the session"
                    : event.kind === "video_changed"
                      ? `Stream changed: ${event.detail ?? ""}`
                      : (event.detail ?? "Session ended")}
              </Typography>
            ))}
          </Stack>
        </Box>
      )}

      <Divider />
      <Box>
        <Typography variant="subtitle2">Performance</Typography>
        <Typography variant="body2" color="text.secondary" sx={{ mb: 1.5 }}>
          Measured on the host, plus the client's reports of lost packets. The client's decode time isn't included.
        </Typography>
        {performance ? (
          <Stack sx={{ gap: 2 }}>
            <Facts
              rows={[
                ["Streamed", `${duration(performance.streaming_ms)} (${performance.windows} one-second windows)`],
                ["Frame rate", `${performance.fps_avg.toFixed(1)} fps average · ${performance.fps_min.toFixed(0)} fps slowest second`],
                ...(performance.source_fps_avg != null ? [["Game frame rate", `${performance.source_fps_avg.toFixed(1)} fps average`] as [string, string]] : []),
                ["Bitrate", `${bitrate(performance.encoded_bitrate_avg_bps)} encoded · ${bitrate(performance.wire_bitrate_avg_bps)} on the wire`],
                ...fecRows(entry),
                ...networkRows(entry),
                ...(performance.key_frames != null ? [["Keyframes", `${performance.key_frames}`] as [string, string]] : []),
                ["Dropped", `${performance.stale_frames_dropped} stale frames · ${performance.failed_packets} failed and ${performance.discarded_packets} discarded packets`],
                ...(performance.composited_percent != null
                  ? [["Capture", `${performance.composited_percent.toFixed(0)} % of frames composited, the rest exported directly`] as [string, string]]
                  : []),
                ["GPU", `${percent(performance.gpu_busy_avg_percent)} busy${performance.encoder_busy_avg_percent != null ? `, encoder ${percent(performance.encoder_busy_avg_percent)}` : ""}${performance.gpu_temperature_max_c != null ? `, up to ${performance.gpu_temperature_max_c.toFixed(0)} °C` : ""}`],
                ...(performance.samples_dropped
                  ? [["Statistics", `${performance.samples_dropped} frame samples skipped by the statistics (the stream was unaffected)`] as [string, string]]
                  : []),
              ]}
            />
            {timeline && (
              <SessionCharts
                points={timeline}
                startMs={entry.started_at_ms}
                endMs={entry.ended_at_ms ?? timeline[timeline.length - 1].at_ms}
                targets={{ fps: video?.fps, bitrateBps: video?.bitrate_bps }}
              />
            )}
            {performance.stages.length > 0 && (
              <Table size="small" aria-label="Pipeline stages">
                <TableHead>
                  <TableRow>
                    <TableCell>Stage</TableCell>
                    <TableCell align="right">Average</TableCell>
                    <TableCell align="right">Worst p95</TableCell>
                  </TableRow>
                </TableHead>
                <TableBody>
                  {performance.stages.map((stage) => (
                    <TableRow key={stage.id}>
                      <TableCell>{stage.label}</TableCell>
                      <TableCell align="right">{micros(stage.avg_us)}</TableCell>
                      <TableCell align="right">{micros(stage.p95_max_us)}</TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
            {performance.findings.length > 0 && (
              <Box>
                <Typography variant="subtitle2" sx={{ mb: 0.5 }}>
                  Recurring findings
                </Typography>
                {performance.findings.map((finding) => (
                  <Typography key={finding.id} variant="body2">
                    {finding.title}{" "}
                    <Box component="span" sx={{ color: "text.secondary" }}>
                      ({finding.windows} of {performance.windows} windows)
                    </Box>
                  </Typography>
                ))}
              </Box>
            )}
            <Comparison entry={entry} previous={previous} />
          </Stack>
        ) : (
          <Typography variant="body2" color="text.secondary">
            No statistics: the session ended before a full second was streamed.
          </Typography>
        )}
      </Box>
    </Stack>
  );
}

export function HistoryPageView({ selected, navigate }: { selected: number | null; navigate: (to: string) => void }) {
  const { connected, consoles: snapshot, lastHistoryEntry, notify } = useDaemon();
  const consoles = snapshot?.consoles;
  const [page, setPage] = useState<HistoryPage | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [problemsOnly, setProblemsOnly] = useState(false);
  const [clearing, setClearing] = useState(false);
  const [confirmClear, setConfirmClear] = useState(false);
  const [detail, setDetail] = useState<HistoryEntry | null>(null);

  const requests = useRef(0);
  /// Sessions that ended since the last request; its answer may still show them running.
  const ended = useRef<HistoryEntry[]>([]);

  /// Read a page; `undefined` when a newer request replaced this one.
  const read = useCallback(async (before?: number) => {
    const request = ++requests.current;
    ended.current = [];
    setLoading(true);
    try {
      const answer = await api.history(PAGE, before);
      return request === requests.current ? answer : undefined;
    } finally {
      if (request === requests.current) setLoading(false);
    }
  }, []);

  const load = useCallback(async (keepOlder = false) => {
    try {
      const first = await read();
      if (!first) return;
      const since = ended.current;
      setPage((current) => since.reduce(withEnded, keepOlder && current ? withNewest(current, first) : first));
      setError(null);
    } catch (e) {
      setError(errorMessage(e));
    }
  }, [read]);

  useEffect(() => {
    void load();
  }, [load]);

  // The end of a session is announced only once, so a page that was cut off asks again.
  const missed = useRef(!connected);
  useEffect(() => {
    if (connected && missed.current) void load(true);
    missed.current = !connected;
  }, [connected, load]);

  // A session that just ended is shown without reloading. One that ended before this page opened
  // is in the first answer, or was cleared.
  const seen = useRef(lastHistoryEntry);
  useEffect(() => {
    if (!lastHistoryEntry || lastHistoryEntry === seen.current) return;
    seen.current = lastHistoryEntry;
    ended.current = [...ended.current, lastHistoryEntry];
    setPage((current) => current && withEnded(current, lastHistoryEntry));
  }, [lastHistoryEntry]);

  // The page's copy shows at once; the session itself is fetched for its graphs (pages carry no
  // timeline), and on its own when it is not on the loaded page.
  const loaded = selected === null ? undefined : page?.entries.find((entry) => entry.id === selected);
  const pageReady = page !== null;
  useEffect(() => {
    if (selected === null) {
      setDetail(null);
      return;
    }
    // Pages carry no timeline; keep the one on screen until the session is fetched again.
    if (loaded) setDetail((shown) => (shown?.id === loaded.id ? { ...loaded, timeline: shown.timeline } : loaded));
    if (!pageReady) return;
    let current = true;
    api.historyEntry(selected).then(
      (entry) => current && setDetail(entry),
      (e) => {
        if (!current || loaded) return;
        notify("warning", errorMessage(e));
        navigate("history");
      },
    );
    return () => {
      current = false;
    };
  }, [selected, loaded, pageReady, notify, navigate]);

  const loadOlder = async () => {
    if (!page || page.entries.length === 0) return;
    try {
      const older = await read(page.entries[page.entries.length - 1].id);
      if (!older) return;
      const since = ended.current;
      setPage((current) => current && since.reduce(withEnded, withOlder(current, older)));
    } catch (e) {
      notify("error", errorMessage(e));
    }
  };

  const clear = async () => {
    setClearing(true);
    try {
      await api.clearHistory();
      setConfirmClear(false);
      notify("success", "Session history cleared.");
      await load();
    } catch (e) {
      notify("error", errorMessage(e));
    } finally {
      setClearing(false);
    }
  };

  const entries = useMemo(
    () => (page?.entries ?? []).filter((entry) => !problemsOnly || entry.stop?.unexpected),
    [page, problemsOnly],
  );

  if (detail) {
    const all = page?.entries ?? [];
    const previous = all.find(
      (entry) => entry.application === detail.application && entry.started_at_ms < detail.started_at_ms && entry.performance,
    );
    return (
      <>
        <PageHeader
          title={detail.foreground_application ?? detail.application}
          subtitle={`Session of ${when(detail.started_at_ms)}`}
          actions={
            <Button startIcon={<ArrowBack />} onClick={() => navigate("history")}>
              All sessions
            </Button>
          }
        />
        <Card>
          <CardContent sx={{ p: { xs: 2, sm: 3 } }}>
            <SessionDetail entry={detail} previous={previous} consoles={consoles} />
          </CardContent>
        </Card>
        {detail.stop?.unexpected && (
          <Typography variant="body2" color="text.secondary" sx={{ mt: 2 }}>
            Reporting a problem? A support bundle from <b>Diagnostics</b> includes the service log and the last two minutes
            of statistics.{" "}
            <Button size="small" onClick={() => navigate("diagnostics")}>
              Open Diagnostics
            </Button>
          </Typography>
        )}
      </>
    );
  }

  return (
    <>
      <PageHeader
        title="Session history"
        subtitle="Past sessions, how they ended and how they performed."
        actions={
          <>
            <Button variant="outlined" startIcon={loading ? <CircularProgress size={16} /> : <Refresh />} disabled={loading} onClick={() => void load()}>
              Refresh
            </Button>
            <Button
              variant="outlined"
              color="error"
              startIcon={<DeleteSweepOutlined />}
              disabled={!page?.available || page.total === 0}
              onClick={() => setConfirmClear(true)}
            >
              Clear
            </Button>
          </>
        }
      />
      {error && <Alert severity="error" sx={{ mb: 2 }}>{error}</Alert>}
      {page && !page.available && (
        <Alert severity="info" sx={{ mb: 2 }}>
          {page.error ?? "Session history is off."} Turn it on in <b>Settings → History &amp; logs</b>.
        </Alert>
      )}
      {page?.available && page.error && (
        <Alert severity="warning" sx={{ mb: 2 }}>
          {page.error}
        </Alert>
      )}
      {page?.available && (
        <Stack direction="row" sx={{ alignItems: "center", justifyContent: "space-between", mb: 1, flexWrap: "wrap", gap: 1 }}>
          <Typography variant="body2" color="text.secondary">
            {page.total} session{page.total === 1 ? "" : "s"} · kept for {page.retention_days} days (at most {page.max_sessions})
          </Typography>
          <FormControlLabel
            control={<Switch checked={problemsOnly} onChange={(event) => setProblemsOnly(event.target.checked)} />}
            label="Only unexpected stops"
          />
        </Stack>
      )}
      {page?.available && (
        <Card>
          {entries.length === 0 ? (
            <CardContent sx={{ p: 3 }}>
              <Typography color="text.secondary">
                {problemsOnly ? "No session ended unexpectedly." : "No sessions yet."}
              </Typography>
            </CardContent>
          ) : (
            entries.map((entry, index) => (
              <Box key={entry.id}>
                {index > 0 && <Divider />}
                <Row entry={entry} consoles={consoles} onOpen={() => navigate(`history?session=${entry.id}`)} />
              </Box>
            ))
          )}
        </Card>
      )}
      {page && page.entries.length < page.total && (
        <Stack sx={{ alignItems: "center", mt: 2 }}>
          <Button disabled={loading} onClick={() => void loadOlder()}>
            Show older sessions
          </Button>
        </Stack>
      )}
      <ConfirmDialog
        open={confirmClear}
        title="Clear the session history?"
        confirm="Clear history"
        destructive
        busy={clearing}
        onConfirm={() => void clear()}
        onClose={() => setConfirmClear(false)}
      >
        All recorded sessions will be deleted. Pairing and settings aren't affected.
      </ConfirmDialog>
    </>
  );
}
