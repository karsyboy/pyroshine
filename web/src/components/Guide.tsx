import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import FormControlLabel from "@mui/material/FormControlLabel";
import Stack from "@mui/material/Stack";
import Switch from "@mui/material/Switch";
import Typography from "@mui/material/Typography";
import { DISPLAY_FONT, MONO_FONT } from "../theme";

// A tour for new operators, after upstream Moonshine's control-panel guide: the page goes dark
// except one part, which glows, and a card tells what that part does. It moves across the pages,
// opens by itself until it is turned off (in this browser), and the sidebar opens it again.
// A part is found by its `data-guide` attribute; without it, the page heading is lit.

export interface GuideStep {
  /// The route to open (a page, optionally with `?tab=`).
  page: string;
  /// The `data-guide` value of the part to light up.
  target: string;
  title: string;
  text: string;
}

export const GUIDE_STEPS: GuideStep[] = [
  { page: "dashboard", target: "pages", title: "Pages", text: "Pyroshine has six pages. Select one here to open it." },
  {
    page: "dashboard",
    target: "stream",
    title: "Stream",
    text: "This panel shows which device streams which application. While one streams, it shows the latency, bitrate and frame rate, and you can end the session here.",
  },
  {
    page: "dashboard",
    target: "notifications",
    title: "Notifications",
    text: "The bell shows pairing requests, a new release and the server's recent events. The number shows what waits for you.",
  },
  {
    page: "clients",
    target: "pairing",
    title: "Pair a device",
    text: "To add a device, select this computer in Moonlight or Pyrolight. It shows a PIN, and its request appears here: enter that PIN to approve it.",
  },
  {
    page: "clients",
    target: "clients",
    title: "Paired devices",
    text: "These devices can stream from this computer. Rename one to find it easily, or unpair it to remove its access.",
  },
  {
    page: "library",
    target: "applications",
    title: "Your applications",
    text: "What clients see in their app list: applications you add, and games the launchers below find. Hide one that clients should not see.",
  },
  {
    page: "library",
    target: "launchers",
    title: "Game launchers",
    text: "Steam, Lutris, Heroic, Bottles and Faugus Launcher are scanned by themselves, and the list follows when you install or remove a game.",
  },
  {
    page: "play",
    target: "play",
    title: "Play in this browser",
    text: "Select an application to stream it to this browser, with a gamepad, the microphone and an on-screen controller.",
  },
  {
    page: "settings",
    target: "settings",
    title: "Settings",
    text: "Each setting says when it takes effect: now, at the next stream or after a restart. Save writes config.toml. Updates and Maintenance are tabs here.",
  },
  {
    page: "logs",
    target: "health",
    title: "Logs",
    text: "The startup checks, recent events and the GPU's load. If you find a bug, download the support bundle here and attach it to your report.",
  },
];

const STORAGE_KEY = "pyroshine-guide";

/** Whether the guide opens by itself (until it is turned off in this browser). */
export function guideAtStart(storage: Pick<Storage, "getItem"> | null = localStorageOrNull()): boolean {
  try {
    return storage?.getItem(STORAGE_KEY) !== "off";
  } catch {
    return true;
  }
}

function rememberAtStart(enabled: boolean) {
  try {
    if (enabled) window.localStorage.removeItem(STORAGE_KEY);
    else window.localStorage.setItem(STORAGE_KEY, "off");
  } catch {
    /* Private mode: it opens again on the next visit. */
  }
}

function localStorageOrNull(): Storage | null {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/** Where the card goes: below the part, then above, then at its right or left, else over its bottom. */
export function placeCard(
  part: { top: number; bottom: number; left: number; right: number },
  card: { width: number; height: number },
  view: { width: number; height: number },
  gap = 12,
): { x: number; y: number } {
  const clampX = (x: number) => Math.max(gap, Math.min(view.width - card.width - gap, x));
  const clampY = (y: number) => Math.max(gap, Math.min(view.height - card.height - gap, y));
  if (part.bottom + gap + card.height <= view.height - gap) return { x: clampX(part.left), y: part.bottom + gap };
  if (part.top - gap - card.height >= gap) return { x: clampX(part.left), y: part.top - gap - card.height };
  if (part.right + gap + card.width <= view.width - gap) return { x: part.right + gap, y: clampY(part.top) };
  if (part.left - gap - card.width >= gap) return { x: part.left - gap - card.width, y: clampY(part.top) };
  return { x: clampX(part.left), y: view.height - card.height - gap };
}

function findPart(step: GuideStep): Element | null {
  const part = document.querySelector(`[data-guide="${step.target}"]`);
  if (part && part.getClientRects().length) return part;
  return document.querySelector("main h1");
}

export function Guide({ onClose, navigate, current }: { onClose: () => void; navigate: (to: string) => void; current: string }) {
  const [index, setIndex] = useState(0);
  const [atStart, setAtStart] = useState(guideAtStart);
  const hole = useRef<HTMLDivElement>(null);
  const card = useRef<HTMLDivElement>(null);
  const next = useRef<HTMLButtonElement>(null);
  const from = useRef(current);
  const step = GUIDE_STEPS[index];
  const last = index === GUIDE_STEPS.length - 1;

  const close = useCallback(() => {
    rememberAtStart(atStart);
    navigate(from.current);
    onClose();
  }, [atStart, navigate, onClose]);

  // Open the step's page, then bring its part into view once the page has rendered.
  useEffect(() => {
    navigate(step.page);
    const frame = requestAnimationFrame(() => {
      const part = findPart(step);
      if (part instanceof HTMLElement) {
        part.scrollIntoView({ block: part.offsetHeight < window.innerHeight * 0.6 ? "center" : "start" });
      }
    });
    next.current?.focus();
    return () => cancelAnimationFrame(frame);
  }, [step, navigate]);

  // Follow the part every frame: pages render again when data arrives, and they scroll and resize.
  useLayoutEffect(() => {
    let frame = 0;
    let previous = "";
    const track = () => {
      frame = requestAnimationFrame(track);
      const part = findPart(step);
      if (!part || !hole.current || !card.current) return;
      const rect = part.getBoundingClientRect();
      const view = { width: document.documentElement.clientWidth, height: window.innerHeight };
      const pad = 6;
      const box = {
        top: Math.max(4, rect.top - pad),
        bottom: Math.min(view.height - 4, rect.bottom + pad),
        left: Math.max(4, rect.left - pad),
        right: Math.min(view.width - 4, rect.right + pad),
      };
      const size = { width: card.current.offsetWidth, height: card.current.offsetHeight };
      const key = [box.top, box.bottom, box.left, box.right, view.width, view.height, size.width, size.height].join();
      if (key === previous) return;
      previous = key;
      Object.assign(hole.current.style, {
        top: `${box.top}px`,
        left: `${box.left}px`,
        width: `${Math.max(0, box.right - box.left)}px`,
        height: `${Math.max(0, box.bottom - box.top)}px`,
      });
      const { x, y } = placeCard(box, size, view);
      card.current.style.left = `${x}px`;
      card.current.style.top = `${y}px`;
    };
    frame = requestAnimationFrame(track);
    return () => cancelAnimationFrame(frame);
  }, [step]);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        close();
      } else if (event.key === "ArrowRight") {
        event.preventDefault();
        if (last) close();
        else setIndex((i) => i + 1);
      } else if (event.key === "ArrowLeft" && index > 0) {
        event.preventDefault();
        setIndex((i) => i - 1);
      }
    };
    document.addEventListener("keydown", onKey, true);
    return () => document.removeEventListener("keydown", onKey, true);
  }, [close, index, last]);

  return (
    <>
      {/* Clicks outside the card reach nothing behind the guide. */}
      <Box sx={{ position: "fixed", inset: 0, zIndex: 1500 }} />
      <Box
        ref={hole}
        aria-hidden="true"
        sx={{
          position: "fixed",
          zIndex: 1501,
          pointerEvents: "none",
          borderRadius: 0,
          boxShadow: "0 0 0 2px #ffb27a, 0 0 16px 4px rgba(255, 138, 61, 0.65), 0 0 0 200vmax rgba(8, 6, 24, 0.7)",
          transition: "top .2s ease, left .2s ease, width .2s ease, height .2s ease",
          animation: "guide-glow 2.4s ease-in-out infinite",
          "@keyframes guide-glow": {
            "50%": { boxShadow: "0 0 0 2px #ffb27a, 0 0 16px 4px rgba(255, 138, 61, 0.25), 0 0 0 200vmax rgba(8, 6, 24, 0.7)" },
          },
          "@media (prefers-reduced-motion: reduce)": { animation: "none", transition: "none" },
        }}
      />
      <Box
        ref={card}
        role="dialog"
        aria-modal="true"
        aria-labelledby="guide-title"
        aria-describedby="guide-text"
        sx={{
          position: "fixed",
          zIndex: 1502,
          top: 0,
          left: 0,
          width: "min(340px, calc(100vw - 24px))",
          p: 2,
          display: "grid",
          gap: 1.25,
          bgcolor: "background.paper",
          border: 1,
          borderColor: "primary.main",
          borderRadius: 1,
          boxShadow: 8,
        }}
      >
        <Typography sx={{ fontFamily: MONO_FONT, fontSize: 12, color: "primary.main" }}>
          {index + 1} / {GUIDE_STEPS.length}
        </Typography>
        <Typography id="guide-title" component="h2" sx={{ fontFamily: DISPLAY_FONT, fontSize: 22, lineHeight: 1.1, textTransform: "lowercase" }}>
          {step.title}
        </Typography>
        <Typography id="guide-text" variant="body2" color="text.secondary">
          {step.text}
        </Typography>
        <FormControlLabel
          control={<Switch size="small" checked={atStart} onChange={(event) => setAtStart(event.target.checked)} />}
          label={<Typography variant="body2" color="text.secondary">Show the guide at start</Typography>}
        />
        <Stack direction="row" sx={{ gap: 1, alignItems: "center" }}>
          <Button size="small" variant="text" color="inherit" onClick={close}>
            Close
          </Button>
          <Box sx={{ flexGrow: 1 }} />
          {index > 0 && (
            <Button size="small" variant="outlined" onClick={() => setIndex(index - 1)}>
              Back
            </Button>
          )}
          <Button ref={next} size="small" variant="contained" onClick={() => (last ? close() : setIndex(index + 1))}>
            {last ? "Done" : "Next"}
          </Button>
        </Stack>
      </Box>
    </>
  );
}
