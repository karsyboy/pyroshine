import { useEffect, useMemo, useRef, useState, type KeyboardEvent as ReactKeyboardEvent } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import ButtonBase from "@mui/material/ButtonBase";
import Drawer from "@mui/material/Drawer";
import FormControlLabel from "@mui/material/FormControlLabel";
import IconButton from "@mui/material/IconButton";
import MenuItem from "@mui/material/MenuItem";
import Stack from "@mui/material/Stack";
import Switch from "@mui/material/Switch";
import TextField from "@mui/material/TextField";
import ToggleButton from "@mui/material/ToggleButton";
import ToggleButtonGroup from "@mui/material/ToggleButtonGroup";
import Typography from "@mui/material/Typography";
import useMediaQuery from "@mui/material/useMediaQuery";
import Close from "@mui/icons-material/Close";
import PlayArrow from "@mui/icons-material/PlayArrow";
import Tune from "@mui/icons-material/Tune";
import { api, artworkUrl, errorMessage } from "../api/client";
import type { LibraryApplication } from "../api/types";
import { PageHeader } from "../components/common";
import { useGamepadActions } from "../components/gamepad";
import { DISPLAY_FONT, MONO_FONT, NIGHT, PIXEL_CORNERS_SMALL } from "../theme";
import { CHOOSING } from "../state/profiles";
import { useDaemon } from "../state/daemon";
import { useLibrary } from "../state/library";
import { loadEngine, type BrowserCodec, type StreamEngine } from "../stream/engine";

/** The stream settings, remembered in this browser. */
export interface PlaySettings {
  /** "screen" (the stream window's size: this display's in full screen) or "WIDTHxHEIGHT". */
  resolution: string;
  fps: number;
  bitrateMbps: number;
  codec: BrowserCodec | "auto";
  /** Full chroma (4:4:4), when the codec is PyroWave. */
  yuv444: boolean;
  hdr: boolean;
  audioChannels: number;
  fullscreen: boolean;
  stats: boolean;
  controller: boolean;
  rawMouse: boolean;
}

export const DEFAULT_SETTINGS: PlaySettings = {
  resolution: "screen",
  fps: 60,
  bitrateMbps: 20,
  codec: "auto",
  yuv444: false,
  hdr: false,
  audioChannels: 2,
  fullscreen: true,
  stats: false,
  controller: false,
  rawMouse: true,
};

const STORAGE_KEY = "pyroshine-play";
/** Applications with their own settings: { [application key]: a full copy of the settings }. */
const APP_STORAGE_KEY = "pyroshine-play-apps";
/** The applications this browser streamed, most recent first (application keys). */
const RECENT_STORAGE_KEY = "pyroshine-play-recent";
const RECENT_LIMIT = 100;

/** Settings an application can have its own value for. Full screen is this device's, for all. */
type AppSettings = Omit<PlaySettings, "fullscreen">;
export type AppSettingsMap = Record<string, AppSettings>;

/** Codecs the menu offers. Chromium refuses Pixelforge's AV1 key frames ("marked as type key but
 * wasn't a key frame"), though dav1d and Moonlight decode them, so AV1 is not offered until that is
 * understood; Automatic chooses HEVC or H.264 first anyway. PyroWave needs WebGPU here and a host
 * that encodes it (`hostCodecs`, the capability IDs). Desktop capabilities are probed at
 * launch, so its PyroWave choice must not depend on Game Mode's startup advertisement. */
export function offeredCodecs(decodable: BrowserCodec[], hostCodecs: string[], desktop = false): BrowserCodec[] {
  return decodable.filter((codec) => codec !== "av1" && (codec !== "pyrowave" || desktop || hostCodecs.includes("pyrowave")));
}

/** The bitrate PyroWave needs for a picture, in Mb/s: about 1 bit per pixel (1.5 with full chroma),
 * so 125 Mb/s at 1080p60, within the 500 Mb/s the stream allows. */
export function pyrowaveBitrateMbps(width: number, height: number, fps: number, yuv444: boolean): number {
  return Math.max(20, Math.min(500, Math.round((width * height * fps * (yuv444 ? 1.5 : 1)) / 1e6)));
}
const RESOLUTIONS = ["1280x720", "1920x1080", "2560x1440", "3840x2160"];
const FRAME_RATES = [30, 60, 90, 120, 144];

export function loadSettings(storage: Pick<Storage, "getItem"> | null): PlaySettings {
  try {
    const saved = JSON.parse(storage?.getItem(STORAGE_KEY) ?? "{}") as Partial<PlaySettings>;
    return { ...DEFAULT_SETTINGS, ...saved };
  } catch {
    return DEFAULT_SETTINGS;
  }
}

function save(key: string, value: unknown) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    /* Private mode: the settings last for this page only. */
  }
}

/** Per-application settings; an entry missing a newer option takes the default's. */
export function loadAppSettings(storage: Pick<Storage, "getItem"> | null): AppSettingsMap {
  try {
    const saved = JSON.parse(storage?.getItem(APP_STORAGE_KEY) ?? "{}") as unknown;
    if (!saved || typeof saved !== "object" || Array.isArray(saved)) return {};
    const apps: AppSettingsMap = {};
    for (const [key, value] of Object.entries(saved as Record<string, unknown>)) {
      if (value && typeof value === "object" && !Array.isArray(value)) {
        const { fullscreen: _device, ...rest } = { ...DEFAULT_SETTINGS, ...(value as Partial<PlaySettings>) };
        apps[key] = rest;
      }
    }
    return apps;
  } catch {
    return {};
  }
}

/** The settings a stream of `key` uses: its own, or the defaults. Full screen is always the
 * default's. */
export function effectiveSettings(defaults: PlaySettings, apps: AppSettingsMap, key: string | null | undefined): PlaySettings {
  const own = key ? apps[key] : undefined;
  return own ? { ...own, fullscreen: defaults.fullscreen } : defaults;
}

export function loadRecent(storage: Pick<Storage, "getItem"> | null): string[] {
  try {
    const saved = JSON.parse(storage?.getItem(RECENT_STORAGE_KEY) ?? "[]") as unknown;
    return Array.isArray(saved) ? saved.filter((key): key is string => typeof key === "string") : [];
  } catch {
    return [];
  }
}

/** `recent` with `key` moved to the front. */
export function markPlayed(recent: string[], key: string): string[] {
  return [key, ...recent.filter((other) => other !== key)].slice(0, RECENT_LIMIT);
}

/** The shelf order: the running application, then the recently played ones (most recent first),
 * then the rest by name. */
export function playOrder<T extends { key: string; id: number; title: string }>(applications: T[], recent: string[], runningId: number | null): T[] {
  const rank = new Map(recent.map((key, at) => [key, at]));
  const place = (application: T) => (application.id === runningId ? -1 : (rank.get(application.key) ?? Number.MAX_SAFE_INTEGER));
  return [...applications].sort((a, b) => place(a) - place(b) || a.title.localeCompare(b.title));
}

/** Short texts for each setting where `settings` differs from `base`. */
export function settingsDifferences(settings: AppSettings, base: AppSettings, codecName: (codec: string) => string): string[] {
  const differences: string[] = [];
  if (settings.resolution !== base.resolution) differences.push(settings.resolution === "screen" ? "This screen" : settings.resolution.replace("x", " × "));
  if (settings.fps !== base.fps) differences.push(`${settings.fps} FPS`);
  if (settings.bitrateMbps !== base.bitrateMbps) differences.push(`${settings.bitrateMbps} Mb/s`);
  if (settings.codec !== base.codec) differences.push(settings.codec === "auto" ? "Automatic codec" : codecName(settings.codec));
  if (settings.codec === "pyrowave" && settings.yuv444 !== base.yuv444) differences.push(settings.yuv444 ? "4:4:4" : "4:2:0");
  if (settings.hdr !== base.hdr) differences.push(settings.hdr ? "HDR" : "No HDR");
  if (settings.audioChannels !== base.audioChannels) differences.push(settings.audioChannels === 2 ? "Stereo" : `${settings.audioChannels === 6 ? "5.1" : "7.1"} audio`);
  if (settings.stats !== base.stats) differences.push(settings.stats ? "Statistics" : "No statistics");
  if (settings.controller !== base.controller) differences.push(settings.controller ? "On-screen controller" : "No on-screen controller");
  if (settings.rawMouse !== base.rawMouse) differences.push(settings.rawMouse ? "Raw mouse" : "Accelerated mouse");
  return differences;
}

/** The stream size for a resolution setting: this display's pixels for "screen", made even (H.264
 * and HEVC 4:2:0 crop in 2-pixel units). */
export function streamSize(resolution: string, screenSize: { width: number; height: number; ratio: number }) {
  const [width, height] =
    resolution === "screen"
      ? [screenSize.width * screenSize.ratio, screenSize.height * screenSize.ratio]
      : resolution.split("x").map(Number);
  const even = (value: number) => Math.max(2, Math.round(value / 2) * 2);
  return { width: even(width), height: even(height) };
}

function localStorageOrNull(): Storage | null {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/** The next selection in a grid of `count` items, `columns` wide, after a move. Up and down keep
 * the column; down from the row above a short last row lands on the last item. */
export function moveSelection(index: number, count: number, columns: number, dx: number, dy: number): number {
  if (count === 0) return 0;
  const width = Math.max(1, columns);
  if (dy !== 0) {
    const next = index + dy * width;
    if (next < 0) return index;
    if (next >= count) return Math.floor(index / width) < Math.floor((count - 1) / width) ? count - 1 : index;
    return next;
  }
  return Math.max(0, Math.min(count - 1, index + dx));
}

/** One line for the stage: what the next stream asks for. */
export function settingsSummary(settings: PlaySettings, codecName: string | null): string {
  const resolution = settings.resolution === "screen" ? "This screen" : settings.resolution.replace("x", " × ");
  const parts = [resolution, `${settings.fps} FPS`, `${settings.bitrateMbps} Mb/s`, codecName ?? "Automatic codec"];
  if (settings.codec === "pyrowave" && codecName && settings.yuv444) parts.push("4:4:4");
  if (settings.hdr) parts.push("HDR");
  return parts.join(" · ");
}

export function PlayPage() {
  const daemon = useDaemon();
  const library = useLibrary(daemon.connected);
  const touch = useMediaQuery("(pointer: coarse)");
  const [engine, setEngine] = useState<StreamEngine | null>(null);
  const [engineError, setEngineError] = useState<string | null>(null);
  const [decodable, setDecodable] = useState<BrowserCodec[]>([]);
  // Why this browser shows no HDR: for the WebCodecs codecs, and for PyroWave (WebGPU).
  const [hdrProblems, setHdrProblems] = useState<{ video: string | null; pyrowave: string | null }>({ video: null, pyrowave: null });
  const [defaults, setDefaults] = useState<PlaySettings>(() => loadSettings(localStorageOrNull()));
  const [appSettings, setAppSettings] = useState<AppSettingsMap>(() => loadAppSettings(localStorageOrNull()));
  const [recent, setRecent] = useState<string[]>(() => loadRecent(localStorageOrNull()));
  const [ended, setEnded] = useState<{ message: string; failed: boolean } | null>(null);
  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  // What the drawer edits: the defaults (null) or an application's own settings (its key), and the
  // application it was opened for, which it offers to switch to.
  const [editing, setEditing] = useState<string | null>(null);
  const [drawerApp, setDrawerApp] = useState<LibraryApplication | null>(null);
  const [streaming, setStreaming] = useState(false);
  const grid = useRef<HTMLDivElement>(null);

  useEffect(() => {
    let live = true;
    loadEngine()
      .then(async (loaded) => {
        const [codecs, video, pyrowave] = await Promise.all([loaded.decodableCodecs(), loaded.hdrProblem(), loaded.hdrProblem("pyrowave")]);
        if (!live) return;
        setEngine(loaded);
        setDecodable(codecs);
        setHdrProblems({ video, pyrowave });
      })
      .catch((error) => live && setEngineError(errorMessage(error)));
    return () => {
      live = false;
    };
  }, []);

  // A change of the defaults, or of the edited application's settings: its first change copies the
  // defaults. Full screen is this device's, so it always goes to the defaults.
  const setSettings = (change: Partial<PlaySettings>) => {
    const { fullscreen, ...appChange } = change;
    if (editing === null || fullscreen !== undefined) {
      const next = { ...defaults, ...(editing === null ? change : { fullscreen }) };
      setDefaults(next);
      save(STORAGE_KEY, next);
    }
    if (editing !== null && Object.keys(appChange).length > 0) {
      const { fullscreen: _device, ...base } = effectiveSettings(defaults, appSettings, editing);
      const next = { ...appSettings, [editing]: { ...base, ...appChange } };
      setAppSettings(next);
      save(APP_STORAGE_KEY, next);
    }
  };
  const useDefaults = (key: string) => {
    const { [key]: _removed, ...rest } = appSettings;
    setAppSettings(rest);
    save(APP_STORAGE_KEY, rest);
    setEditing(null);
  };

  const missing = engine?.missingFeatures() ?? null;
  const hostCodecs = useMemo(() => (daemon.server?.capabilities.codecs ?? []).map((codec) => codec.id), [daemon.server]);
  const gameCodecs = useMemo(() => offeredCodecs(decodable, hostCodecs), [decodable, hostCodecs]);
  const desktopCodecs = useMemo(() => offeredCodecs(decodable, hostCodecs, true), [decodable, hostCodecs]);
  const speakers = engine?.speakerChannels() ?? 2;
  const session = daemon.session?.session ?? null;
  const phase = daemon.session?.phase ?? "idle";
  const applications = useMemo(
    () =>
      playOrder(
        (library.snapshot?.applications ?? []).filter((application) => application.offered),
        recent,
        session?.application.id ?? null,
      ),
    [library.snapshot, recent, session?.application.id],
  );
  const version = library.snapshot?.generation ?? 0;
  const index = Math.max(0, applications.findIndex((application) => application.key === selectedKey));
  const selected = applications[index] ?? null;
  const codecLabel = (codec: string) => engine?.CODEC_NAMES[codec as BrowserCodec] ?? codec;
  // How an application's own settings differ from the defaults, for its tile and the stage.
  const differences = (key: string | undefined) => {
    const own = key ? appSettings[key] : undefined;
    if (!own) return null;
    const { fullscreen: _device, ...base } = defaults;
    return settingsDifferences(own, base, codecLabel);
  };
  // The codec, HDR and chroma that a stream with `settings` gets on this browser and host.
  const capabilities = (settings: PlaySettings, desktop: boolean) => {
    const codecs = desktop ? desktopCodecs : gameCodecs;
    const pyrowave = settings.codec === "pyrowave" && codecs.includes("pyrowave");
    const serverHdr = !desktop && (daemon.server?.capabilities.hdr_advertised ?? false) && (!pyrowave || hostCodecs.includes("pyrowave_hdr"));
    const hdrProblem = pyrowave ? hdrProblems.pyrowave : hdrProblems.video;
    const full444 = desktop || hostCodecs.includes("pyrowave_444");
    return { codecs, serverHdr, hdrProblem, full444, yuv444: pyrowave && settings.yuv444 && full444 };
  };

  const play = (application: LibraryApplication | null, title: string) => {
    if (!engine) return;
    const applicationId = application?.id ?? null;
    // A resumed session uses its application's settings.
    const key = application?.key ?? applications.find((candidate) => candidate.id === session?.application.id)?.key;
    const settings = effectiveSettings(defaults, appSettings, key);
    const desktop = application
      ? application.mode === "desktop"
      : session?.capture?.mode === "desktop" || applications.find((candidate) => candidate.id === session?.application.id)?.mode === "desktop";
    const { codecs, serverHdr, hdrProblem, yuv444 } = capabilities(settings, desktop);
    if (application) {
      const next = markPlayed(recent, application.key);
      setRecent(next);
      save(RECENT_STORAGE_KEY, next);
    }
    setEnded(null);
    setStreaming(true);
    const size = streamSize(settings.resolution, {
      width: window.screen.width,
      height: window.screen.height,
      ratio: window.devicePixelRatio || 1,
    });
    // In this click: the engine starts audio and full screen in the user gesture. From a gamepad
    // there is no gesture: the stream opens in the page, and audio starts at the next key or click.
    engine.open({
      applicationId,
      title,
      ...size,
      // "This screen": the window's size, which is the display's in full screen. The stream
      // follows the window in and out of full screen.
      fit: settings.resolution === "screen",
      fps: settings.fps,
      bitrateKbps: Math.round(settings.bitrateMbps * 1000),
      audioChannels: Math.min(settings.audioChannels, Math.max(2, speakers)),
      hdr: settings.hdr && serverHdr && !hdrProblem,
      codec: settings.codec === "auto" || !codecs.includes(settings.codec) ? undefined : settings.codec,
      yuv444,
      rawMouse: settings.rawMouse,
      fullscreen: settings.fullscreen,
      stats: settings.stats,
      controller: settings.controller,
      requestToken: () => api.streamToken(),
      onClose: (message, failed) => {
        setStreaming(false);
        setEnded({ message, failed });
      },
    });
  };

  // It belongs to the device that chooses. Without that it ends by itself.
  const choosing = session?.choosing_profile ?? false;
  const resumable = session !== null && !choosing && (phase === "client_disconnected" || phase === "reconnecting");
  // While a session runs, the stage shows it: resume it here, or see that another device has it.
  const running = session ? (applications.find((application) => application.id === session.application.id) ?? null) : null;
  const featured = session ? running : selected;
  const featuredDesktop = session ? session.capture?.mode === "desktop" || featured?.mode === "desktop" : featured?.mode === "desktop";
  const codecs = featuredDesktop ? desktopCodecs : gameCodecs;
  const ready = engine !== null && missing === null && codecs.length > 0;
  const featuredTitle = session ? session.application.title : (selected?.title ?? null);
  const canPlay = ready && !streaming && (session ? resumable : selected !== null);
  const stageStatus = streaming
    ? "Streaming in this browser"
    : session
      ? choosing
        ? `${CHOOSING} on another device`
        : resumable
          ? "Running · its client left"
          : "Running on another device"
      : (featured?.source_label ?? null);

  const launch = () => {
    if (!canPlay) return;
    if (session) play(null, session.application.title);
    else if (selected) play(selected, selected.title);
  };

  /** Open the drawer: an application's settings (its own, or the defaults until it has its own
   * once changed), or the defaults. */
  const openSettings = (application: LibraryApplication | null, own: boolean) => {
    setDrawerApp(application);
    setEditing(application && own ? application.key : null);
    setSettingsOpen(true);
  };
  const featuredForSettings = () => (session ? running : selected);
  const openFeaturedSettings = () => {
    const application = featuredForSettings();
    openSettings(application, application !== null && appSettings[application.key] !== undefined);
  };

  const tile = (at: number) => grid.current?.querySelectorAll<HTMLElement>("[data-tile]")[at] ?? null;
  const select = (at: number) => {
    const application = applications[at];
    if (!application) return;
    setSelectedKey(application.key);
    const element = tile(at);
    element?.focus({ preventScroll: true });
    element?.scrollIntoView({ block: "nearest", behavior: "smooth" });
  };
  const columns = () => (grid.current ? getComputedStyle(grid.current).gridTemplateColumns.split(" ").filter(Boolean).length : 1);
  const move = (dx: number, dy: number) => select(moveSelection(index, applications.length, columns(), dx, dy));

  const padConnected = useGamepadActions(!streaming, (action) => {
    if (settingsOpen) {
      if (action === "back" || action === "menu") setSettingsOpen(false);
      return;
    }
    if (action === "left") move(-1, 0);
    else if (action === "right") move(1, 0);
    else if (action === "up") move(0, -1);
    else if (action === "down") move(0, 1);
    else if (action === "accept") launch();
    else if (action === "menu") openFeaturedSettings();
  });

  // The keyboard drives the shelf from anywhere on the page, not only from a focused tile: the
  // arrow keys, Home and End choose, Enter plays. Not while a stream runs, the drawer is open, or
  // another control (a field, a button, a link) has focus.
  const pageKeys = useRef<(event: KeyboardEvent) => void>(() => {});
  pageKeys.current = (event: KeyboardEvent) => {
    if (streaming || settingsOpen || event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey) return;
    const focused = document.activeElement;
    if (focused && focused !== document.body) return;
    const moves: Record<string, [number, number]> = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] };
    if (moves[event.key]) {
      event.preventDefault();
      move(...moves[event.key]);
    } else if (event.key === "Home" || event.key === "End") {
      event.preventDefault();
      select(event.key === "Home" ? 0 : applications.length - 1);
    } else if (event.key === "Enter") {
      event.preventDefault();
      launch();
    }
  };
  useEffect(() => {
    const listener = (event: KeyboardEvent) => pageKeys.current(event);
    document.addEventListener("keydown", listener);
    return () => document.removeEventListener("keydown", listener);
  }, []);

  const onGridKey = (event: ReactKeyboardEvent) => {
    const moves: Record<string, [number, number]> = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] };
    const step = moves[event.key];
    if (step) {
      event.preventDefault();
      move(...step);
    } else if (event.key === "Home" || event.key === "End") {
      event.preventDefault();
      select(event.key === "Home" ? 0 : applications.length - 1);
    }
  };

  const featuredSettings = effectiveSettings(defaults, appSettings, featured?.key);
  const codecName = featuredSettings.codec !== "auto" && codecs.includes(featuredSettings.codec) ? codecLabel(featuredSettings.codec) : null;
  const featuredOwn = featured ? appSettings[featured.key] !== undefined : false;
  const editedSettings = effectiveSettings(defaults, appSettings, editing);
  const editedDesktop = editing !== null && drawerApp?.mode === "desktop";
  const edited = capabilities(editedSettings, editedDesktop);

  return (
    <Box>
      <PageHeader
        title="Play"
        subtitle={
          touch
            ? "Tap a game, then Play. Press and hold a game for its own settings."
            : "Stream a game to this browser. Use the mouse, arrow keys or a gamepad to choose; right-click or long-press a game for its own settings."
        }
      />
      <Stack spacing={2.5}>
        {engineError && <Alert severity="error">The stream engine did not load: {engineError}</Alert>}
        {missing && <Alert severity="warning">{missing}</Alert>}
        {engine && !missing && codecs.length === 0 && (
          <Alert severity="warning">This browser can't decode any of the video codecs. Make sure hardware decoding is on.</Alert>
        )}
        {ended && (
          <Alert severity={ended.failed ? "error" : "info"} onClose={() => setEnded(null)}>
            {ended.message}
          </Alert>
        )}
        {library.error && <Alert severity="error">{library.error.message}</Alert>}

        <Stage
          application={featured}
          title={featuredTitle}
          version={version}
          status={stageStatus}
          action={streaming ? "Playing" : session ? (resumable ? "Resume here" : "Playing elsewhere") : "Play"}
          canPlay={canPlay}
          summary={`${featuredOwn ? "Own settings · " : ""}${settingsSummary(featuredSettings, codecName)}`}
          note={session && !resumable && !streaming ? "End the other stream to play here." : null}
          onPlay={launch}
          onSettings={openFeaturedSettings}
        />

        {applications.length === 0 && library.snapshot && (
          <Typography color="text.secondary">No applications yet. Add one on the Applications page.</Typography>
        )}
        <Box
          ref={grid}
          role="list"
          aria-label="Applications"
          onKeyDown={onGridKey}
          sx={{ display: "grid", gap: { xs: 1.5, sm: 2.5 }, gridTemplateColumns: { xs: "repeat(auto-fill, minmax(104px, 1fr))", sm: "repeat(auto-fill, minmax(132px, 1fr))" } }}
        >
          {applications.map((application, at) => (
            <Box role="listitem" key={application.key}>
              <Tile
                application={application}
                version={version}
                selected={at === index}
                differences={differences(application.key)}
                onSelect={() => (at === index && !session ? launch() : select(at))}
                onPlay={() => {
                  select(at);
                  if (engine && !missing && !session && (application.mode === "desktop" ? desktopCodecs : gameCodecs).length > 0) play(application, application.title);
                }}
                onSettings={() => {
                  select(at);
                  openSettings(application, true);
                }}
              />
            </Box>
          ))}
        </Box>
        {applications.length > 0 && <ControlHints gamepad={padConnected} />}
      </Stack>

      <SettingsDrawer
        open={settingsOpen}
        onClose={() => setSettingsOpen(false)}
        settings={editedSettings}
        setSettings={setSettings}
        application={drawerApp}
        own={editing !== null && appSettings[editing] !== undefined}
        editingApplication={editing !== null}
        onScope={(application) => setEditing(application ? drawerApp!.key : null)}
        onUseDefaults={() => editing !== null && useDefaults(editing)}
        codecs={edited.codecs}
        codecNames={engine?.CODEC_NAMES}
        full444={edited.full444}
        desktop={editedDesktop}
        speakers={speakers}
        serverHdr={edited.serverHdr}
        hdrProblem={edited.hdrProblem}
      />
    </Box>
  );
}

/** Box art, or without it a night-sky poster with the title's initial, so the grid stays even. */
function Poster({ application, title, version }: { application: LibraryApplication | null; title: string; version: number }) {
  if (application?.artwork) {
    return <Box component="img" src={artworkUrl(application.key, version)} alt="" sx={{ display: "block", width: "100%", aspectRatio: "2 / 3", objectFit: "cover" }} />;
  }
  return (
    <Box
      aria-hidden="true"
      sx={{
        aspectRatio: "2 / 3",
        display: "grid",
        placeItems: "center",
        background: `linear-gradient(180deg, ${NIGHT.sky} 0%, #1b1340 60%, #3a1d4a 100%)`,
        fontFamily: DISPLAY_FONT,
        // The initial scales with the poster (container units), from a 104 px tile to the stage.
        containerType: "inline-size",
        lineHeight: 1,
        color: NIGHT.ember,
        textShadow: "0 3px 0 #5a1d00",
        textTransform: "lowercase",
        "& > span": { fontSize: "40cqi" },
      }}
    >
      <span>{Array.from(title.trim())[0] ?? "?"}</span>
    </Box>
  );
}

/** The featured application, large, on a night stage with its art blurred behind. The stage stays
 * dark in both schemes, like the banner, so it carries the dark palette. */
function Stage({
  application,
  title,
  version,
  status,
  action,
  canPlay,
  summary,
  note,
  onPlay,
  onSettings,
}: {
  application: LibraryApplication | null;
  title: string | null;
  version: number;
  status: string | null;
  action: string;
  canPlay: boolean;
  summary: string;
  note: string | null;
  onPlay: () => void;
  onSettings: () => void;
}) {
  const art = application?.artwork ? artworkUrl(application.key, version) : null;
  return (
    <Box
      component="section"
      aria-label="Selected application"
      data-dark=""
      sx={{ position: "relative", overflow: "hidden", color: "text.primary", bgcolor: NIGHT.sky, border: 1, borderColor: "divider", borderRadius: 1 }}
    >
      {art && (
        <Box
          aria-hidden="true"
          sx={{ position: "absolute", inset: -48, backgroundImage: `url(${art})`, backgroundSize: "cover", backgroundPosition: "center", filter: "blur(40px) saturate(1.3)", opacity: 0.5 }}
        />
      )}
      <Box
        aria-hidden="true"
        sx={{
          position: "absolute",
          inset: 0,
          background: art
            ? "linear-gradient(90deg, rgba(14, 10, 31, 0.94) 0%, rgba(14, 10, 31, 0.7) 50%, rgba(14, 10, 31, 0.35) 100%)"
            : "radial-gradient(120% 140% at 100% 100%, rgba(255, 138, 61, 0.16) 0%, rgba(14, 10, 31, 0) 60%)",
        }}
      />
      <Stack direction="row" sx={{ position: "relative", gap: { xs: 2, sm: 3.5 }, p: { xs: 2, sm: 3.5 }, alignItems: "center" }}>
        <Box sx={{ width: { xs: 92, sm: 148 }, flexShrink: 0, boxShadow: "0 12px 32px rgba(0, 0, 0, 0.5)" }}>
          <Poster application={application} title={title ?? "?"} version={version} />
        </Box>
        <Box sx={{ minWidth: 0, flex: 1 }}>
          {status && (
            <Typography variant="overline" sx={{ display: "block", color: "text.secondary", lineHeight: 1.4 }}>
              {status}
            </Typography>
          )}
          <Typography
            component="h2"
            sx={{ fontFamily: DISPLAY_FONT, fontWeight: 600, fontSize: { xs: 26, sm: 40 }, lineHeight: 1.05, overflowWrap: "anywhere", mt: 0.5 }}
          >
            {title ?? "Nothing to play yet"}
          </Typography>
          <Stack direction="row" sx={{ gap: 1.25, mt: { xs: 2, sm: 3 }, flexWrap: "wrap" }}>
            <Button variant="contained" size="large" startIcon={<PlayArrow />} disabled={!canPlay} onClick={onPlay} sx={{ px: 3, fontWeight: 600 }}>
              {action}
            </Button>
            <Button variant="outlined" size="large" startIcon={<Tune />} onClick={onSettings}>
              Stream settings
            </Button>
          </Stack>
          <Typography variant="body2" sx={{ mt: 1.5, color: "text.secondary", fontFamily: MONO_FONT, fontSize: 12.5 }}>
            {note ?? summary}
          </Typography>
        </Box>
      </Stack>
    </Box>
  );
}

/** How long a touch stays down to open the application's settings. */
const LONG_PRESS_MS = 500;

function Tile({
  application,
  version,
  selected,
  differences,
  onSelect,
  onPlay,
  onSettings,
}: {
  application: LibraryApplication;
  version: number;
  selected: boolean;
  /** How its own settings differ from the defaults; null without its own settings. */
  differences: string[] | null;
  onSelect: () => void;
  onPlay: () => void;
  onSettings: () => void;
}) {
  // A long touch opens the settings, and the click that ends it does not play. Right-click, the
  // context menu key and Android's long press arrive as `contextmenu`; iOS needs the timer.
  const press = useRef<{ timer: number | null; opened: boolean }>({ timer: null, opened: false });
  const cancelPress = () => {
    if (press.current.timer !== null) window.clearTimeout(press.current.timer);
    press.current.timer = null;
  };
  // Only a touch is followed by a click to swallow: a right-click or the context menu key is not.
  const openSettings = () => {
    press.current.opened = press.current.timer !== null;
    cancelPress();
    onSettings();
  };
  useEffect(() => cancelPress, []);
  const own = differences !== null;
  const ownText = own ? `Own settings${differences.length > 0 ? `: ${differences.join(", ")}` : ""}` : null;
  return (
    <ButtonBase
      data-tile=""
      tabIndex={selected ? 0 : -1}
      aria-current={selected ? "true" : undefined}
      aria-label={`${application.title}${ownText ? `. ${ownText}` : ""}${selected ? ". Press Enter to play" : ""}`}
      title={ownText ?? undefined}
      onClick={() => {
        if (press.current.opened) {
          press.current.opened = false;
          return;
        }
        onSelect();
      }}
      onDoubleClick={onPlay}
      onContextMenu={(event) => {
        event.preventDefault();
        openSettings();
      }}
      onPointerDown={(event) => {
        press.current.opened = false;
        if (event.pointerType !== "touch") return;
        cancelPress();
        press.current.timer = window.setTimeout(openSettings, LONG_PRESS_MS);
      }}
      onPointerUp={cancelPress}
      onPointerCancel={cancelPress}
      onPointerLeave={cancelPress}
      sx={(theme) => ({
        position: "relative",
        WebkitTouchCallout: "none",
        display: "block",
        width: "100%",
        textAlign: "left",
        borderRadius: 1,
        transition: "transform .15s ease, opacity .15s ease",
        opacity: selected ? 1 : 0.82,
        transform: selected ? "translateY(-4px)" : "none",
        "&:hover": { opacity: 1 },
        "& .poster": {
          overflow: "hidden",
          borderRadius: 1,
          outline: selected ? `3px solid ${theme.vars!.palette.primary.main}` : `1px solid ${theme.vars!.palette.divider}`,
          outlineOffset: selected ? 2 : 0,
          boxShadow: selected ? "0 10px 28px rgba(255, 138, 61, 0.28)" : "none",
          transition: "box-shadow .15s ease",
        },
        "&.Mui-focusVisible .poster": { outline: `3px solid ${theme.vars!.palette.primary.main}`, outlineOffset: 2 },
        "@media (prefers-reduced-motion: reduce)": { transition: "none", transform: "none" },
      })}
    >
      <Box className="poster">
        <Poster application={application} title={application.title} version={version} />
      </Box>
      {own && (
        <Box
          aria-hidden="true"
          sx={{ position: "absolute", top: 6, right: 6, display: "grid", placeItems: "center", width: 26, height: 26, borderRadius: "50%", bgcolor: "rgba(14, 10, 31, 0.82)", color: NIGHT.ember }}
        >
          <Tune sx={{ fontSize: 16 }} />
        </Box>
      )}
      <Typography
        variant="body2"
        title={application.title}
        sx={{ mt: 1, px: 0.25, fontWeight: selected ? 600 : 500, color: selected ? "text.primary" : "text.secondary", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}
      >
        {application.title}
      </Typography>
    </ButtonBase>
  );
}

/** The engine's reasons are clauses ("this display is not in HDR mode"); shown alone, a sentence. */
const sentence = (text: string) => `${text.charAt(0).toUpperCase()}${text.slice(1)}${/[.!?]$/.test(text) ? "" : "."}`;

/** A profile's button legend, for the gamepad when one is connected and for the keyboard. */
function ControlHints({ gamepad }: { gamepad: boolean }) {
  const hints: [string, string][] = gamepad
    ? [["A", "Play"], ["Y", "Stream settings"], ["✥", "Choose"]]
    : [["Enter", "Play"], ["← →", "Choose"], ["Double-click", "Play at once"], ["Right-click", "Game's settings"]];
  return (
    // Phones show the keyboard's legend only with a gamepad connected.
    <Stack
      direction="row"
      sx={{ display: { xs: gamepad ? "flex" : "none", sm: "flex" }, gap: 2.5, flexWrap: "wrap", justifyContent: "flex-end", color: "text.secondary" }}
      aria-hidden="true"
    >
      {hints.map(([key, label]) => (
        <Stack key={label} direction="row" sx={{ gap: 0.75, alignItems: "center", fontSize: 13 }}>
          <Box
            component="kbd"
            sx={{
              minWidth: 22,
              px: 0.75,
              textAlign: "center",
              fontFamily: MONO_FONT,
              fontSize: 11.5,
              lineHeight: "20px",
              clipPath: PIXEL_CORNERS_SMALL,
              bgcolor: "background.raised",
              color: "text.primary",
            }}
          >
            {key}
          </Box>
          {label}
        </Stack>
      ))}
    </Stack>
  );
}

function SettingsDrawer({
  open,
  onClose,
  settings,
  setSettings,
  application,
  own,
  editingApplication,
  onScope,
  onUseDefaults,
  codecs,
  codecNames,
  full444,
  desktop,
  speakers,
  serverHdr,
  hdrProblem,
}: {
  open: boolean;
  onClose: () => void;
  settings: PlaySettings;
  setSettings: (change: Partial<PlaySettings>) => void;
  /** The application the drawer was opened for, if any: it can switch to its settings. */
  application: LibraryApplication | null;
  /** The edited application has its own settings (not the defaults). */
  own: boolean;
  /** The drawer edits the application's settings, not the defaults. */
  editingApplication: boolean;
  onScope: (application: boolean) => void;
  onUseDefaults: () => void;
  codecs: BrowserCodec[];
  codecNames: Record<string, string> | undefined;
  /** The host encodes PyroWave 4:4:4, or the desktop probe will check it. */
  full444: boolean;
  desktop: boolean;
  speakers: number;
  serverHdr: boolean;
  hdrProblem: string | null;
}) {
  const toggle = (key: "fullscreen" | "controller" | "stats" | "rawMouse", label: string, detail: string) => (
    <FormControlLabel
      key={key}
      sx={{ alignItems: "flex-start", m: 0, gap: 1.5, justifyContent: "space-between", flexDirection: "row-reverse" }}
      control={<Switch checked={settings[key]} onChange={(event) => setSettings({ [key]: event.target.checked })} />}
      label={
        <Box sx={{ pt: 0.75 }}>
          <Typography variant="body2" sx={{ fontWeight: 500 }}>
            {label}
          </Typography>
          <Typography variant="caption" color="text.secondary">
            {detail}
          </Typography>
        </Box>
      }
    />
  );
  const pyrowave = settings.codec === "pyrowave" && codecs.includes("pyrowave");
  // PyroWave takes several times the bitrate of the other codecs: choosing it raises a lower bitrate
  // to what this picture needs.
  const pyrowaveBitrate = (yuv444: boolean) => {
    const size = streamSize(settings.resolution, {
      width: window.screen.width,
      height: window.screen.height,
      ratio: window.devicePixelRatio || 1,
    });
    return pyrowaveBitrateMbps(size.width, size.height, settings.fps, yuv444 && full444);
  };
  const withPyroWaveBitrate = (yuv444: boolean) => {
    const needed = pyrowaveBitrate(yuv444);
    return settings.bitrateMbps < needed ? { bitrateMbps: needed } : {};
  };
  return (
    <Drawer anchor="right" open={open} onClose={onClose} slotProps={{ paper: { sx: { width: "min(380px, 100vw)", p: 3, pt: "max(24px, env(safe-area-inset-top))", pb: "max(24px, env(safe-area-inset-bottom))", gap: 2.5 } } }}>
      <Stack direction="row" sx={{ alignItems: "center", justifyContent: "space-between" }}>
        <Typography component="h2" sx={{ fontFamily: DISPLAY_FONT, fontSize: 24, textTransform: "lowercase" }}>
          Stream settings
        </Typography>
        <IconButton aria-label="Close" onClick={onClose}>
          <Close />
        </IconButton>
      </Stack>
      {application && (
        <ToggleButtonGroup
          exclusive
          fullWidth
          size="small"
          value={editingApplication ? "application" : "defaults"}
          onChange={(_, value) => value && onScope(value === "application")}
          aria-label="Settings for"
          sx={{ mt: -1 }}
        >
          <ToggleButton value="defaults">All games</ToggleButton>
          <ToggleButton value="application" sx={{ minWidth: 0 }}>
            <Box component="span" sx={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
              {application.title}
            </Box>
          </ToggleButton>
        </ToggleButtonGroup>
      )}
      <Typography variant="body2" color="text.secondary" sx={{ mt: -1.5 }}>
        {!editingApplication
          ? "The defaults, for every game without its own settings. Saved in this browser."
          : own
            ? `${application?.title ?? "This game"} has its own settings, saved in this browser.`
            : `${application?.title ?? "This game"} uses the defaults. A change here gives it its own settings.`}
      </Typography>
      {editingApplication && own && (
        <Button variant="outlined" size="small" onClick={onUseDefaults} sx={{ alignSelf: "flex-start", mt: -1 }}>
          Use the defaults again
        </Button>
      )}
      <TextField select label="Resolution" value={settings.resolution} onChange={(event) => setSettings({ resolution: event.target.value })}>
        <MenuItem value="screen">This screen</MenuItem>
        {RESOLUTIONS.map((resolution) => (
          <MenuItem key={resolution} value={resolution}>
            {resolution.replace("x", " × ")}
          </MenuItem>
        ))}
      </TextField>
      <TextField select label="Frame rate" value={settings.fps} onChange={(event) => setSettings({ fps: Number(event.target.value) })}>
        {FRAME_RATES.map((fps) => (
          <MenuItem key={fps} value={fps}>
            {fps} FPS
          </MenuItem>
        ))}
      </TextField>
      <TextField
        type="number"
        label="Bitrate (Mb/s)"
        value={settings.bitrateMbps}
        slotProps={{ htmlInput: { min: 1, max: 500, step: 1 } }}
        helperText={
          pyrowave
            ? `PyroWave needs far more than the other codecs: about ${pyrowaveBitrate(settings.yuv444)} Mb/s for this picture (1 bit per pixel, 1.5 with 4:4:4), on a fast wired network.`
            : undefined
        }
        onChange={(event) => {
          const value = Number(event.target.value);
          if (Number.isFinite(value) && value > 0) setSettings({ bitrateMbps: Math.min(500, value) });
        }}
      />
      <TextField
        select
        label="Video codec"
        value={settings.codec === "auto" || codecs.includes(settings.codec) ? settings.codec : "auto"}
        onChange={(event) => {
          const codec = event.target.value as PlaySettings["codec"];
          setSettings({ codec, ...(codec === "pyrowave" ? withPyroWaveBitrate(settings.yuv444) : {}) });
        }}
        helperText={
          desktop
            ? "The desktop GPU is checked when streaming starts. Automatic selects a compatible codec; PyroWave is only used when selected explicitly."
            : codecs.includes("pyrowave")
              ? "Automatic chooses HEVC or H.264. PyroWave, only when chosen here, is decoded with WebGPU: the least delay, for several times the bitrate."
              : undefined
        }
      >
        <MenuItem value="auto">Automatic</MenuItem>
        {codecs.map((codec) => (
          <MenuItem key={codec} value={codec}>
            {codecNames?.[codec] ?? codec}
          </MenuItem>
        ))}
      </TextField>
      {pyrowave && full444 && (
        <FormControlLabel
          sx={{ alignItems: "flex-start", m: 0, gap: 1.5, justifyContent: "space-between", flexDirection: "row-reverse" }}
          control={
            <Switch
              checked={settings.yuv444}
              onChange={(event) => setSettings({ yuv444: event.target.checked, ...(event.target.checked ? withPyroWaveBitrate(true) : {}) })}
            />
          }
          label={
            <Box sx={{ pt: 0.75 }}>
              <Typography variant="body2" sx={{ fontWeight: 500 }}>
                Full chroma (4:4:4)
              </Typography>
              <Typography variant="caption" color="text.secondary">
                Colour at full resolution, for sharp coloured text. It takes about half more bitrate.
              </Typography>
            </Box>
          }
        />
      )}
      <TextField select label="Audio" value={settings.audioChannels} onChange={(event) => setSettings({ audioChannels: Number(event.target.value) })}>
        <MenuItem value={2}>Stereo</MenuItem>
        <MenuItem value={6} disabled={speakers < 6}>
          5.1 surround
        </MenuItem>
        <MenuItem value={8} disabled={speakers < 8}>
          7.1 surround
        </MenuItem>
      </TextField>
      <Stack sx={{ gap: 1.5 }}>
        <FormControlLabel
          sx={{ alignItems: "flex-start", m: 0, gap: 1.5, justifyContent: "space-between", flexDirection: "row-reverse" }}
          control={
            <Switch
              checked={settings.hdr && serverHdr && !hdrProblem}
              disabled={!serverHdr || hdrProblem !== null}
              onChange={(event) => setSettings({ hdr: event.target.checked })}
            />
          }
          label={
            <Box sx={{ pt: 0.75 }}>
              <Typography variant="body2" sx={{ fontWeight: 500 }}>
                HDR
              </Typography>
              <Typography variant="caption" color="text.secondary">
                {desktop ? "Desktop Mode captures SDR content." : !serverHdr ? "HDR isn't available on this host." : hdrProblem ? sentence(hdrProblem) : "10-bit HDR10 when the game renders HDR."}
              </Typography>
            </Box>
          }
        />
        {/* An iPhone has no full screen for pages; from the home screen, the app fills the screen. */}
        {document.fullscreenEnabled && toggle(
          "fullscreen",
          "Full screen",
          `${
            settings.resolution === "screen"
              ? "Start the stream in full screen, at this display's size. Off, it starts in this window, at the window's size. The stream's Full screen button switches, and the stream follows."
              : "Start the stream in full screen."
          }${editingApplication ? " For all games on this device." : ""}`,
        )}
        {toggle("controller", "On-screen controller", "Touch controls for phones and tablets. The stream's menu shows and hides them too.")}
        {toggle("stats", "Statistics", "Show latency, frame rate and bitrate.")}
        {toggle("rawMouse", "Raw mouse motion", "Turn off mouse acceleration.")}
      </Stack>
    </Drawer>
  );
}
