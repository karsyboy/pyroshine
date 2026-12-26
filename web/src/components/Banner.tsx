import { memo, type ReactNode } from "react";
import Box from "@mui/material/Box";

// The header art: a pixel night with mountains, pines and a campfire, Pyroshine's counterpart to
// Moonshine's moonlit wizard. Drawn as an SVG from a fixed seed, on an 8-pixel grid, with crisp
// edges, so it stays sharp at any width and costs no image download. While a client streams, the
// fire burns higher and embers rise.

const WIDTH = 1600;
const HEIGHT = 220;
const PX = 8;

/** A small deterministic generator, so the scene is the same on every load. */
function random(seed: number) {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

// The fire sits right of the middle and the moon left of the corner, clear of the wordmark (left)
// and the controls (top right) at every width.
const MOON = { x: 1160, y: 64 };
const FIRE_X = 880;

const snap = (value: number) => Math.round(value / PX) * PX;

/** A mountain ridge as a polygon with stepped edges, `drop` pixels lower (for a rim light). */
function ridge(seed: number, base: number, amplitude: number, step: number, drop = 0): string {
  const next = random(seed);
  const points: string[] = [`0,${HEIGHT}`];
  let y = base - next() * amplitude;
  for (let x = 0; x <= WIDTH; x += step) {
    const target = base - amplitude * (0.15 + 0.85 * Math.abs(Math.sin((x / WIDTH) * Math.PI * (2.2 + seed % 3) + seed)) * next());
    // Climb or fall in pixel stairs towards the next peak.
    const stairs = Math.max(1, Math.round(step / PX));
    for (let i = 1; i <= stairs; i++) {
      const sx = x + (i * step) / stairs;
      y += (target - y) / (stairs - i + 1);
      points.push(`${snap(sx - step / stairs)},${snap(y) + drop}`, `${snap(sx)},${snap(y) + drop}`);
    }
  }
  points.push(`${WIDTH},${HEIGHT}`);
  return points.join(" ");
}

function pine(x: number, ground: number, size: number, key: string) {
  const rows = [];
  for (let row = 0; row < size; row++) {
    const half = (row + 1) * (PX / 2) + PX / 2;
    rows.push(<rect key={row} x={x - snap(half)} y={ground - (size - row) * PX - PX * 2} width={snap(half) * 2} height={PX} />);
  }
  return (
    <g key={key}>
      {rows}
      <rect x={x - PX / 2} y={ground - PX * 2} width={PX} height={PX * 2} />
    </g>
  );
}

const Scene = memo(function Scene({ live, compact }: { live: boolean; compact: boolean }) {
  const next = random(7);
  const stars = Array.from({ length: 140 }, (_, i) => {
    const x = snap(next() * WIDTH);
    const y = snap(next() * (HEIGHT * 0.62));
    const big = next() > 0.86;
    return (
      <rect
        key={i}
        x={x}
        y={y}
        width={big ? PX / 2 : PX / 4}
        height={big ? PX / 2 : PX / 4}
        className={next() > 0.7 ? "twinkle" : undefined}
        style={{ animationDelay: `${(i % 9) * 0.37}s` }}
      />
    );
  });
  const pines = random(11);
  const trees = Array.from({ length: 34 }, (_, i) => {
    const x = snap(pines() * WIDTH);
    if (Math.abs(x - FIRE_X) < 130) return null; // The clearing around the fire.
    return pine(x, HEIGHT, 5 + Math.floor(pines() * 6), `p${i}`);
  });
  const moon = Array.from({ length: 11 }, (_, row) => {
    const y = row - 5;
    const half = Math.round(Math.sqrt(30.25 - y * y));
    return <rect key={row} x={MOON.x - half * PX} y={MOON.y + y * PX - PX / 2} width={half * 2 * PX} height={PX} />;
  });
  const fireX = FIRE_X;
  const ground = HEIGHT - PX * 2;
  const embers = Array.from({ length: 12 }, (_, i) => (
    <rect
      key={i}
      className="ember"
      x={fireX - PX * 3 + (i % 6) * PX}
      y={ground - PX * 6}
      width={PX / 2}
      height={PX / 2}
      style={{ animationDelay: `${i * 0.31}s`, animationDuration: `${2.2 + (i % 4) * 0.45}s` }}
    />
  ));
  // Compact (phones and tablets) anchors the scene left, so a phone shows the sky and ridges
  // rather than the fire behind the wordmark.
  return (
    <svg
      viewBox={`0 0 ${WIDTH} ${HEIGHT}`}
      preserveAspectRatio={compact ? "xMinYMax slice" : "xMidYMax slice"}
      shapeRendering="crispEdges"
      aria-hidden="true"
    >
      <defs>
        <linearGradient id="sky" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0" stopColor="#0b0819" />
          <stop offset="0.55" stopColor="#1b1340" />
          <stop offset="1" stopColor="#3a1d4a" />
        </linearGradient>
        <radialGradient id="halo">
          <stop offset="0" stopColor="#f4efd8" stopOpacity="0.28" />
          <stop offset="1" stopColor="#f4efd8" stopOpacity="0" />
        </radialGradient>
        <radialGradient id="glow" cx={fireX} cy={ground} r="260" gradientUnits="userSpaceOnUse">
          <stop offset="0" stopColor="#ff8a3d" stopOpacity={live ? 0.55 : 0.32} />
          <stop offset="1" stopColor="#ff8a3d" stopOpacity="0" />
        </radialGradient>
      </defs>
      <rect width={WIDTH} height={HEIGHT} fill="url(#sky)" />
      {/* Dithered bands near the horizon, as pixel art shades a gradient. */}
      {Array.from({ length: 6 }, (_, band) => (
        <g key={band} fill="#4a2457" opacity={0.08 + band * 0.04}>
          {Array.from({ length: WIDTH / (PX * 2) }, (_, i) => (
            <rect key={i} x={i * PX * 2 + (band % 2) * PX} y={HEIGHT * 0.5 + band * PX * 2} width={PX} height={PX} />
          ))}
        </g>
      ))}
      <g fill="#e9e4ff">{stars}</g>
      {/* A pixel moon with craters and a halo, on the right. */}
      <circle cx={MOON.x} cy={MOON.y} r={PX * 11} fill="url(#halo)" />
      <g fill="#f4efd8">{moon}</g>
      <g fill="#d9d1b4">
        <rect x={MOON.x - PX * 2} y={MOON.y - PX * 2} width={PX * 2} height={PX} />
        <rect x={MOON.x + PX} y={MOON.y + PX} width={PX * 2} height={PX * 2} />
        <rect x={MOON.x - PX * 3} y={MOON.y + PX * 2} width={PX} height={PX} />
        <rect x={MOON.x + PX * 2} y={MOON.y - PX * 3} width={PX} height={PX} />
      </g>
      <polygon points={ridge(3, HEIGHT * 0.68, HEIGHT * 0.52, 96)} fill="#5b4a9a" />
      <polygon points={ridge(3, HEIGHT * 0.68, HEIGHT * 0.52, 96, PX)} fill="#2d2160" />
      <polygon points={ridge(5, HEIGHT * 0.84, HEIGHT * 0.36, 64)} fill="#3a2a72" />
      <polygon points={ridge(5, HEIGHT * 0.84, HEIGHT * 0.36, 64, PX)} fill="#22174a" />
      <rect width={WIDTH} height={HEIGHT} fill="url(#glow)" />
      <polygon points={ridge(9, HEIGHT * 0.93, HEIGHT * 0.2, 48)} fill="#170f32" />
      <g fill="#100a24">{trees}</g>
      <rect y={ground} width={WIDTH} height={PX * 2} fill="#100a24" />
      {/* The campfire: logs, then the flame in three pixel layers. */}
      <g transform={`translate(${fireX} ${ground}) scale(1.5)`}>
        <rect x={-PX * 4} y={-PX} width={PX * 8} height={PX} fill="#5b3420" />
        <rect x={-PX * 3} y={-PX * 2} width={PX * 6} height={PX} fill="#7a4428" />
        <g className={live ? "flame live" : "flame"}>
          <rect x={-PX * 3} y={-PX * 5} width={PX * 6} height={PX * 3} fill="#ff6b2b" />
          <rect x={-PX * 2} y={-PX * 7} width={PX * 4} height={PX * 2} fill="#ff6b2b" />
          <rect x={-PX} y={-PX * 9} width={PX * 2} height={PX * 2} fill="#ff6b2b" />
          <rect x={-PX * 2} y={-PX * 5} width={PX * 4} height={PX * 3} fill="#ffa53d" />
          <rect x={-PX} y={-PX * 7} width={PX * 2} height={PX * 2} fill="#ffa53d" />
          <rect x={-PX} y={-PX * 4} width={PX * 2} height={PX * 2} fill="#ffe08a" />
        </g>
      </g>
      {live && <g fill="#ffc857">{embers}</g>}
    </svg>
  );
});

/** The header: the scene, with the wordmark and the server's state over it. */
export function Banner({ live, compact, children }: { live: boolean; compact: boolean; children: ReactNode }) {
  return (
    <Box
      component="header"
      sx={{
        position: "relative",
        height: compact ? "calc(104px + env(safe-area-inset-top))" : 196,
        overflow: "hidden",
        bgcolor: "#0e0a1f",
        color: "#eeeaff",
        "& > svg": { position: "absolute", inset: 0, width: "100%", height: "100%" },
        "& .twinkle": { animation: "twinkle 3.2s steps(2) infinite" },
        "& .flame": { transformOrigin: "0 0", animation: "flicker 0.9s steps(3) infinite" },
        "& .flame.live": { animationDuration: "0.5s" },
        "& .ember": { animation: "rise 2.6s linear infinite", opacity: 0 },
        "@keyframes twinkle": { "50%": { opacity: 0.25 } },
        "@keyframes flicker": { "33%": { transform: "scale(0.94, 1.06)" }, "66%": { transform: "scale(1.05, 0.95)" } },
        "@keyframes rise": {
          "0%": { opacity: 0, transform: "translate(0, 0)" },
          "15%": { opacity: 1 },
          "100%": { opacity: 0, transform: "translate(12px, -96px)" },
        },
        "@media (prefers-reduced-motion: reduce)": { "& .twinkle, & .flame, & .ember": { animation: "none" } },
      }}
    >
      <Scene live={live} compact={compact} />
      <Box sx={{ position: "relative", height: "100%" }}>{children}</Box>
    </Box>
  );
}
