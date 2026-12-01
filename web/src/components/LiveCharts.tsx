import { useEffect, useRef, useState, type ReactNode } from "react";
import Box from "@mui/material/Box";
import FormControlLabel from "@mui/material/FormControlLabel";
import Stack from "@mui/material/Stack";
import Switch from "@mui/material/Switch";
import Typography from "@mui/material/Typography";
import type { StreamStats } from "../api/types";
import { HISTORY } from "../state/history";
import { MONO_FONT } from "../theme";
import { bitrate, micros } from "../util/format";

// Home's live graphs, in the style of upstream Moonshine v0.20's Stream panel: canvas plots with a
// stacked pipeline, keyframe ticks, dashed targets, a hover line and a tooltip. Each point is one of
// the server's one-second statistics windows.

/** The latency stack, bottom to top; the colors are the theme's `chart` palette. */
export const STAGES: { id: string; label: string }[] = [
  { id: "capture_queue", label: "Capture wait" },
  { id: "import", label: "Import" },
  { id: "convert", label: "Convert" },
  { id: "submit", label: "Submit" },
  { id: "encode", label: "Encode" },
  { id: "output_queue", label: "Encoder output" },
  { id: "packetize", label: "Packetize" },
  { id: "send_queue", label: "Send wait" },
  { id: "send", label: "Send" },
];

export const stageColor = (id: string) => `var(--mui-palette-chart-${id})`;

const SECONDS = HISTORY;

/** The stream's targets, drawn as dashed lines. */
export interface ChartTargets {
  fps?: number;
  bitrateBps?: number;
}

export function LiveCharts({ history, targets, live }: { history: StreamStats[]; targets: ChartTargets; live: boolean }) {
  const [follow, setFollow] = useState(true);
  const [frozen, setFrozen] = useState<StreamStats[] | null>(null);
  const points = live && !follow && frozen ? frozen : history;
  const gpu = points.some((point) => point.gpu?.busy_percent != null || point.gpu?.encoder_busy_percent != null);
  const span = SECONDS % 60 === 0 ? `${SECONDS / 60} minutes` : `${SECONDS} seconds`;

  return (
    <Box component="section" aria-label="Live graphs" sx={{ mb: 3 }}>
      <Stack direction="row" sx={{ alignItems: "center", justifyContent: "space-between", gap: 2, flexWrap: "wrap", mb: 1.5 }}>
        <Stack direction="row" sx={{ alignItems: "baseline", gap: 1.5, flexWrap: "wrap" }}>
          <Typography variant="h6" component="h2">
            {live ? "Live graphs" : "Last stream"}
          </Typography>
          <Typography variant="body2" color="text.secondary">
            {live ? `Last ${span}` : "Graphs of the stream that ended"}
            {live && !follow && (
              <Box component="span" sx={{ color: "warning.main" }}>
                {" "}
                · Paused. New data still arrives.
              </Box>
            )}
          </Typography>
        </Stack>
        {live && (
          <FormControlLabel
            control={
              <Switch
                size="small"
                checked={follow}
                onChange={(_, checked) => {
                  setFollow(checked);
                  setFrozen(checked ? null : history.slice());
                }}
              />
            }
            label="Follow"
            sx={{ mr: 0, "& .MuiFormControlLabel-label": { fontSize: 14, color: "text.secondary" } }}
          />
        )}
      </Stack>
      <Box
        sx={{
          display: "grid",
          gridTemplateColumns: "repeat(auto-fit, minmax(min(100%, 440px), 1fr))",
          gap: 2,
          opacity: live ? 1 : 0.6,
        }}
      >
        <LatencyChart points={points} />
        <BitrateChart points={points} target={targets.bitrateBps} />
        <FrameRateChart points={points} target={targets.fps} />
        {gpu && <GpuChart points={points} />}
      </Box>
    </Box>
  );
}

/* ---------- Drawing ---------- */

interface Layout {
  ctx: CanvasRenderingContext2D;
  w: number;
  h: number;
  x0: number;
  x1: number;
  y0: number;
  y1: number;
  step: number;
  /** The x of point `i` of `n`, the newest at the right edge. */
  x: (i: number) => number;
  /** The y of a value on the current axis. */
  y: (value: number) => number;
  color: (name: string) => string;
}

/** What a chart draws into, before its axes fix the horizontal layout. */
interface Frame {
  ctx: CanvasRenderingContext2D;
  w: number;
  h: number;
  y0: number;
  y1: number;
  /** Points on the time axis; the newest sits at the right edge. */
  n: number;
  color: (name: string) => string;
}

/** Draws one chart and returns its layout, for the hover line. */
type Draw = (frame: Frame, points: StreamStats[]) => Layout;

function niceMax(value: number, steps: number[]): number {
  for (const step of steps) if (value <= step) return step;
  const magnitude = 10 ** Math.floor(Math.log10(value));
  return Math.ceil(value / magnitude) * magnitude;
}

/** Grid lines with their labels, then the time axis. Returns the layout with `y` set for `max`. */
function axes(base: Frame, max: number, ticks: number[], label: (value: number) => string): Layout {
  const { ctx, w, h } = base;
  ctx.font = `11px ${MONO_FONT}`;
  ctx.lineWidth = 1;
  // As wide as the widest label, so none is cut off.
  const x0 = Math.max(34, Math.ceil(Math.max(0, ...ticks.map((tick) => ctx.measureText(label(tick)).width))) + 10);
  const x1 = w - 6;
  const step = (x1 - x0) / (SECONDS - 1);
  const layout: Layout = {
    ...base,
    x0,
    x1,
    step,
    x: (i) => x1 - (base.n - 1 - i) * step,
    y: (value) => base.y0 - (Math.min(value, max) / max) * (base.y0 - base.y1),
  };
  ctx.strokeStyle = base.color("chart-grid");
  ctx.fillStyle = base.color("text-secondary");
  for (const tick of ticks) {
    const y = Math.round(layout.y(tick)) + 0.5;
    ctx.beginPath();
    ctx.moveTo(x0, y);
    ctx.lineTo(x1, y);
    ctx.stroke();
    ctx.textAlign = "right";
    ctx.textBaseline = "middle";
    ctx.fillText(label(tick), x0 - 6, y);
  }
  ctx.textAlign = "center";
  ctx.textBaseline = "alphabetic";
  for (const fraction of [0, 0.25, 0.5, 0.75]) {
    const seconds = Math.round(SECONDS * (1 - fraction));
    ctx.textAlign = fraction === 0 ? "left" : "center";
    ctx.fillText(`−${seconds} s`, x0 + (x1 - x0) * fraction, h - 3);
  }
  ctx.textAlign = "right";
  ctx.fillText("now", x1, h - 3);
  return layout;
}

function line(layout: Layout, points: StreamStats[], value: (point: StreamStats) => number | null | undefined, color: string, width = 1.5) {
  const { ctx } = layout;
  ctx.beginPath();
  let open = false;
  points.forEach((point, i) => {
    const v = value(point);
    if (v == null || !Number.isFinite(v)) {
      open = false;
      return;
    }
    const x = layout.x(i);
    const y = layout.y(v);
    if (open) ctx.lineTo(x, y);
    else ctx.moveTo(x, y);
    open = true;
  });
  ctx.strokeStyle = color;
  ctx.lineWidth = width;
  ctx.lineJoin = "round";
  ctx.stroke();
}

function area(layout: Layout, points: StreamStats[], value: (point: StreamStats) => number, color: string, alpha = 0.18) {
  const { ctx } = layout;
  if (!points.length) return;
  ctx.beginPath();
  points.forEach((point, i) => (i ? ctx.lineTo(layout.x(i), layout.y(value(point))) : ctx.moveTo(layout.x(i), layout.y(value(point)))));
  ctx.lineTo(layout.x(points.length - 1), layout.y0);
  ctx.lineTo(layout.x(0), layout.y0);
  ctx.closePath();
  ctx.globalAlpha = alpha;
  ctx.fillStyle = color;
  ctx.fill();
  ctx.globalAlpha = 1;
  line(layout, points, value, color);
}

function target(layout: Layout, value: number, color: string) {
  const { ctx } = layout;
  const y = Math.round(layout.y(value)) + 0.5;
  ctx.strokeStyle = color;
  ctx.lineWidth = 1;
  ctx.setLineDash([4, 4]);
  ctx.beginPath();
  ctx.moveTo(layout.x0, y);
  ctx.lineTo(layout.x1, y);
  ctx.stroke();
  ctx.setLineDash([]);
}

function dot(layout: Layout, i: number, value: number, color: string) {
  const { ctx } = layout;
  ctx.fillStyle = color;
  ctx.beginPath();
  ctx.arc(layout.x(i), layout.y(value), 3, 0, Math.PI * 2);
  ctx.fill();
}

/* ---------- One chart ---------- */

interface LegendEntry {
  label: string;
  color: string;
  /** A line (a thin bar) instead of a filled swatch. */
  line?: boolean;
  dashed?: boolean;
}

function Chart({
  title,
  description,
  points,
  draw,
  readout,
  legend,
  tooltip,
}: {
  title: string;
  description: string;
  points: StreamStats[];
  draw: Draw;
  readout: (point: StreamStats, newest: boolean) => ReactNode;
  legend: LegendEntry[];
  tooltip?: (point: StreamStats) => ReactNode;
}) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const [hover, setHover] = useState<number | null>(null);
  const [size, setSize] = useState({ w: 0, h: 0 });
  const scheme = useSchemeVersion();
  const x0 = useRef(34);
  const index = hover != null && hover < points.length ? hover : null;

  useEffect(() => {
    const element = canvas.current;
    if (!element) return;
    const observer = new ResizeObserver(() => setSize({ w: element.clientWidth, h: element.clientHeight }));
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    const element = canvas.current;
    if (!element || !size.w) return;
    const dpr = window.devicePixelRatio || 1;
    element.width = Math.round(size.w * dpr);
    element.height = Math.round(size.h * dpr);
    const ctx = element.getContext("2d");
    if (!ctx) return;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, size.w, size.h);
    const style = getComputedStyle(element);
    const color = (name: string) => style.getPropertyValue(`--mui-palette-${name}`).trim() || "#888";
    const layout = draw({ ctx, w: size.w, h: size.h, y0: size.h - 18, y1: 6, n: points.length, color }, points);
    x0.current = layout.x0;
    if (index != null) {
      const x = Math.round(layout.x(index)) + 0.5;
      ctx.strokeStyle = color("text-secondary");
      ctx.lineWidth = 1;
      ctx.setLineDash([3, 3]);
      ctx.beginPath();
      ctx.moveTo(x, layout.y1);
      ctx.lineTo(x, layout.y0);
      ctx.stroke();
      ctx.setLineDash([]);
    }
  }, [points, size, scheme, index, draw]);

  // Pointer events cover mouse, touch and pen. A horizontal swipe slides over the graph and a
  // vertical one still scrolls the page (touch-action: pan-y).
  const pick = (event: React.PointerEvent<HTMLCanvasElement>) => {
    const element = canvas.current;
    if (!element || !points.length) return;
    const rect = element.getBoundingClientRect();
    const x1 = rect.width - 6;
    const step = (x1 - x0.current) / (SECONDS - 1);
    const i = points.length - 1 - Math.round((x1 - (event.clientX - rect.left)) / step);
    setHover(Math.max(0, Math.min(points.length - 1, i)));
  };

  const newest = points.length ? points[points.length - 1] : null;
  const selected = index != null ? points[index] : newest;
  const tipX = index != null && canvas.current ? tooltipLeft(canvas.current, points.length, index, x0.current) : null;

  return (
    <Box
      sx={{
        position: "relative",
        border: 1,
        borderColor: "divider",
        borderRadius: "3px",
        bgcolor: "background.paper",
        p: 2,
        display: "grid",
        gap: 0.75,
        minWidth: 0,
      }}
    >
      <Stack direction="row" sx={{ alignItems: "baseline", justifyContent: "space-between", gap: "4px 12px", flexWrap: "wrap" }}>
        <Typography variant="subtitle2" component="h3" sx={{ fontWeight: 600 }}>
          {title}
        </Typography>
        <Typography
          component="span"
          sx={{ fontFamily: MONO_FONT, fontSize: 12.5, color: "text.secondary", fontVariantNumeric: "tabular-nums", "& b": { color: "text.primary", fontWeight: 500, fontSize: 15 } }}
        >
          {selected ? readout(selected, index == null) : "Waiting for frames…"}
          {index != null && ` · ${index - points.length + 1} s`}
        </Typography>
      </Stack>
      <Box
        component="canvas"
        ref={canvas}
        role="img"
        aria-label={description}
        onPointerDown={(event) => {
          if (event.pointerType !== "mouse") event.currentTarget.setPointerCapture(event.pointerId);
          pick(event);
        }}
        onPointerMove={(event) => {
          if (event.pointerType === "mouse" || event.currentTarget.hasPointerCapture(event.pointerId)) pick(event);
        }}
        onPointerLeave={(event) => {
          if (event.pointerType === "mouse") setHover(null);
        }}
        onPointerCancel={() => setHover(null)}
        sx={{ width: "100%", height: 140, display: "block", cursor: "crosshair", touchAction: "pan-y", userSelect: "none" }}
      />
      <Stack direction="row" sx={{ flexWrap: "wrap", gap: "4px 12px" }}>
        {legend.map((entry) => (
          <Stack key={entry.label} direction="row" sx={{ alignItems: "center", gap: 0.625 }}>
            <Box
              component="i"
              sx={{
                width: 10,
                height: entry.line ? 0 : 10,
                borderRadius: entry.line ? 0 : "2px",
                bgcolor: entry.line ? "transparent" : entry.color,
                borderTop: entry.line ? `2px ${entry.dashed ? "dashed" : "solid"} ${entry.color}` : 0,
              }}
            />
            <Typography variant="caption" color="text.secondary">
              {entry.label}
            </Typography>
          </Stack>
        ))}
      </Stack>
      {tooltip && selected && index != null && tipX != null && (
        <Box
          role="tooltip"
          sx={{
            position: "absolute",
            zIndex: 3,
            top: 64,
            left: tipX,
            pointerEvents: "none",
            bgcolor: "background.paper",
            border: 1,
            borderColor: "divider",
            borderRadius: "3px",
            px: 1.25,
            py: 1,
            fontFamily: MONO_FONT,
            fontSize: 12,
            boxShadow: "0 6px 20px rgba(0,0,0,.22)",
            minWidth: 340,
          }}
        >
          {tooltip(selected)}
        </Box>
      )}
    </Box>
  );
}

/** Beside the hover line, on the side with more room. */
function tooltipLeft(element: HTMLCanvasElement, n: number, i: number, x0: number): number {
  const width = element.clientWidth;
  const x1 = width - 6;
  const x = x1 - (n - 1 - i) * ((x1 - x0) / (SECONDS - 1)) + 16; // the card's padding
  const tip = 360;
  return Math.max(0, Math.min(width + 32 - tip, x > width / 2 ? x - tip - 12 : x + 12));
}

/** Changes when the light/dark scheme changes, so the canvases redraw in the new colors. */
function useSchemeVersion(): number {
  const [version, setVersion] = useState(0);
  useEffect(() => {
    const bump = () => setVersion((current) => current + 1);
    const media = window.matchMedia("(prefers-color-scheme: dark)");
    media.addEventListener("change", bump);
    const observer = new MutationObserver(bump);
    observer.observe(document.documentElement, { attributes: true });
    return () => {
      media.removeEventListener("change", bump);
      observer.disconnect();
    };
  }, []);
  return version;
}

/* ---------- The four graphs ---------- */

const ms = (us: number | undefined) => (us ?? 0) / 1000;
const stage = (point: StreamStats, id: string) => point.stages.find((s) => s.id === id);

/** The server's stage names, as the stage table shows them; the short names are for older servers. */
function stageLabels(points: StreamStats[]): Map<string, string> {
  const labels = new Map(STAGES.map((s) => [s.id, s.label]));
  for (const s of points[points.length - 1]?.stages ?? []) labels.set(s.id, s.label);
  return labels;
}

function LatencyChart({ points }: { points: StreamStats[] }) {
  const present = STAGES.filter((s) => points.some((point) => stage(point, s.id)));
  const shown = present.length ? present : STAGES.filter((s) => ["import", "convert", "encode", "send"].includes(s.id));
  const labels = stageLabels(points);
  return (
    <Chart
      title="Frame latency"
      description="Time of each pipeline stage per frame, stacked, with the slowest frame of each second"
      points={points}
      draw={drawLatency}
      readout={(point) => {
        const total = stage(point, "total");
        return (
          <>
            <b>{micros(total?.avg_us)}</b> average · {micros(total?.p95_us)} p95 · {micros(total?.max_us)} slowest
          </>
        );
      }}
      legend={[...shown.map((s) => ({ label: labels.get(s.id) ?? s.label, color: stageColor(s.id) })), { label: "Slowest frame", color: "var(--mui-palette-text-primary)", line: true }]}
      tooltip={(point) => <LatencyTooltip point={point} labels={labels} />}
    />
  );
}

const drawLatency: Draw = (frame, points) => {
  const peak = Math.max(1, ...points.map((point) => ms(stage(point, "total")?.max_us)));
  const max = niceMax(peak, [2, 4, 6, 8, 12, 16, 20, 24, 32, 40, 60, 80, 100, 120, 160, 200]);
  const ticks = [0, max / 4, max / 2, (max * 3) / 4, max];
  const layout = axes(frame, max, ticks, (v) => `${+v.toFixed(1)} ms`);
  if (!points.length) return layout;
  const { ctx } = layout;
  let base = points.map(() => 0);
  for (const s of STAGES) {
    const top = points.map((point, i) => base[i] + ms(stage(point, s.id)?.avg_us));
    if (top.every((v, i) => v === base[i])) continue;
    ctx.beginPath();
    points.forEach((_, i) => (i ? ctx.lineTo(layout.x(i), layout.y(top[i])) : ctx.moveTo(layout.x(i), layout.y(top[i]))));
    for (let i = points.length - 1; i >= 0; i--) ctx.lineTo(layout.x(i), layout.y(base[i]));
    ctx.closePath();
    ctx.fillStyle = layout.color(`chart-${s.id}`);
    ctx.fill();
    base = top;
  }
  line(layout, points, (point) => ms(stage(point, "total")?.max_us), layout.color("text-primary"), 1.25);
  return layout;
};

function LatencyTooltip({ point, labels }: { point: StreamStats; labels: Map<string, string> }) {
  const total = stage(point, "total");
  const row = { display: "grid", gridTemplateColumns: "minmax(0, 1fr) 8ch 8ch 8ch", gap: 1, whiteSpace: "nowrap", "& > span:not(:first-of-type)": { textAlign: "right" } } as const;
  return (
    <Box sx={{ display: "grid", gap: 0.25 }}>
      <Box sx={{ ...row, color: "text.secondary" }}>
        <span>Stage</span>
        <span>Average</span>
        <span>p95</span>
        <span>Max</span>
      </Box>
      {STAGES.slice()
        .reverse()
        .map((s) => {
          const value = stage(point, s.id);
          if (!value) return null;
          return (
            <Box key={s.id} sx={row}>
              <span>
                <Box component="i" sx={{ display: "inline-block", width: 8, height: 8, borderRadius: "2px", mr: 0.75, bgcolor: stageColor(s.id) }} />
                {labels.get(s.id) ?? s.label}
              </span>
              <span>{micros(value.avg_us)}</span>
              <span>{micros(value.p95_us)}</span>
              <span>{micros(value.max_us)}</span>
            </Box>
          );
        })}
      {total && (
        <Box sx={{ ...row, borderTop: 1, borderColor: "divider", mt: 0.25, pt: 0.25 }}>
          <span>Total</span>
          <span>{micros(total.avg_us)}</span>
          <span>{micros(total.p95_us)}</span>
          <span>{micros(total.max_us)}</span>
        </Box>
      )}
      <Box sx={{ color: "text.secondary", mt: 0.25 }}>
        {point.frames} frames{point.key_frames ? `, ${point.key_frames} keyframe${point.key_frames === 1 ? "" : "s"}` : ""} in this second
      </Box>
    </Box>
  );
}

function BitrateChart({ points, target: goal }: { points: StreamStats[]; target?: number }) {
  return (
    <Chart
      title="Bitrate"
      description="Bitrate on the wire, with the target bitrate and keyframes marked"
      points={points}
      draw={(frame, pts) => {
        const peak = Math.max(1, ...pts.map((point) => point.wire_bitrate_bps / 1e6), (goal ?? 0) / 1e6);
        const max = niceMax(peak * 1.05, [5, 10, 20, 40, 60, 80, 100, 150, 200, 300, 400, 500, 750, 1000, 1500, 2000, 2500]);
        const layout = axes(frame, max, [0, max / 2, max], (v) => (max >= 1000 ? `${+(v / 1000).toFixed(2)} G` : `${Math.round(v)} M`));
        if (goal) target(layout, goal / 1e6, layout.color("text-secondary"));
        if (!pts.length) return layout;
        const data = layout.color("chart-data");
        line(layout, pts, (point) => point.encoded_bitrate_bps / 1e6, layout.color("chart-second"), 1);
        area(layout, pts, (point) => point.wire_bitrate_bps / 1e6, data);
        const { ctx } = layout;
        ctx.fillStyle = layout.color("primary-main");
        pts.forEach((point, i) => {
          if (!point.key_frames) return;
          const x = Math.round(layout.x(i));
          ctx.fillRect(x - 1, layout.y1, 2, 6);
          ctx.globalAlpha = 0.35;
          ctx.fillRect(x, layout.y1 + 6, 1, layout.y0 - layout.y1 - 6);
          ctx.globalAlpha = 1;
        });
        const last = pts[pts.length - 1];
        dot(layout, pts.length - 1, last.wire_bitrate_bps / 1e6, data);
        return layout;
      }}
      readout={(point) => (
        <>
          <b>{bitrate(point.wire_bitrate_bps)}</b> on the wire · {bitrate(point.encoded_bitrate_bps)} encoded
          {point.key_frames ? " · keyframe" : ""}
        </>
      )}
      legend={[
        { label: "Wire", color: "var(--mui-palette-chart-data)" },
        { label: "Encoded", color: "var(--mui-palette-chart-second)", line: true },
        ...(goal ? [{ label: `Target ${bitrate(goal)}`, color: "var(--mui-palette-text-secondary)", line: true, dashed: true }] : []),
        { label: "Keyframe", color: "var(--mui-palette-primary-main)" },
      ]}
    />
  );
}

function FrameRateChart({ points, target: goal }: { points: StreamStats[]; target?: number }) {
  const game = points.some((point) => point.capture && point.capture.source_fps > 0);
  return (
    <Chart
      title="Frame rate"
      description="Frames sent per second and the game's own frame rate, against the stream's target"
      points={points}
      draw={(frame, pts) => {
        const want = goal || Math.max(60, ...pts.map((point) => point.fps));
        const max = niceMax(want * 1.15, [35, 70, 105, 140, 175, 280]);
        const layout = axes(frame, max, [0, Math.round(want / 2), want], (v) => `${Math.round(v)}`);
        target(layout, want, layout.color("text-secondary"));
        if (!pts.length) return layout;
        if (game) line(layout, pts, (point) => (point.capture ? point.capture.source_fps : null), layout.color("chart-second"), 1.25);
        line(layout, pts, (point) => point.fps, layout.color("chart-data"), 1.75);
        dot(layout, pts.length - 1, pts[pts.length - 1].fps, layout.color("chart-data"));
        return layout;
      }}
      readout={(point) => (
        <>
          <b>{point.fps.toFixed(0)} fps</b>
          {goal ? ` of ${goal}` : ""}
          {point.capture ? ` · game ${point.capture.source_fps === 0 ? "static" : `${point.capture.source_fps.toFixed(0)} fps`}` : ""}
        </>
      )}
      legend={[
        { label: "Sent", color: "var(--mui-palette-chart-data)", line: true },
        ...(game ? [{ label: "Game", color: "var(--mui-palette-chart-second)", line: true }] : []),
        { label: "Target", color: "var(--mui-palette-text-secondary)", line: true, dashed: true },
      ]}
    />
  );
}

function GpuChart({ points }: { points: StreamStats[] }) {
  const encoder = points.some((point) => point.gpu?.encoder_busy_percent != null);
  const busy = points.some((point) => point.gpu?.busy_percent != null);
  return (
    <Chart
      title="GPU"
      description="Capture GPU busy and its video encoder busy, in percent"
      points={points}
      draw={(frame, pts) => {
        const layout = axes(frame, 100, [0, 50, 100], (v) => `${v} %`);
        if (busy) area(layout, pts, (point) => point.gpu?.busy_percent ?? 0, layout.color("warning-main"), 0.14);
        if (encoder) line(layout, pts, (point) => point.gpu?.encoder_busy_percent, layout.color("chart-data"), 1.5);
        return layout;
      }}
      readout={(point) => {
        const gpu = point.gpu;
        if (!gpu) return "No reading";
        const parts = [
          gpu.encoder_busy_percent != null ? `encoder ${gpu.encoder_busy_percent.toFixed(0)} %` : null,
          gpu.core_clock_mhz != null ? `${Math.round(gpu.core_clock_mhz)} MHz` : null,
          gpu.temperature_c != null ? `${gpu.temperature_c.toFixed(0)} °C` : null,
        ].filter(Boolean);
        return (
          <>
            {gpu.busy_percent != null && <b>{gpu.busy_percent.toFixed(0)} % busy</b>}
            {parts.length ? `${gpu.busy_percent != null ? " · " : ""}${parts.join(" · ")}` : ""}
          </>
        );
      }}
      legend={[
        ...(busy ? [{ label: "GPU busy", color: "var(--mui-palette-warning-main)" }] : []),
        ...(encoder ? [{ label: "Video encoder", color: "var(--mui-palette-chart-data)", line: true }] : []),
      ]}
    />
  );
}
