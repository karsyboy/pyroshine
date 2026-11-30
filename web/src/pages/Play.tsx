import { useEffect, useMemo, useState } from "react";
import Alert from "@mui/material/Alert";
import AlertTitle from "@mui/material/AlertTitle";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Card from "@mui/material/Card";
import CardActionArea from "@mui/material/CardActionArea";
import CardContent from "@mui/material/CardContent";
import CardMedia from "@mui/material/CardMedia";
import FormControlLabel from "@mui/material/FormControlLabel";
import MenuItem from "@mui/material/MenuItem";
import Stack from "@mui/material/Stack";
import Switch from "@mui/material/Switch";
import TextField from "@mui/material/TextField";
import Typography from "@mui/material/Typography";
import PlayArrow from "@mui/icons-material/PlayArrow";
import { api, artworkUrl, errorMessage } from "../api/client";
import type { LibraryApplication } from "../api/types";
import { PageHeader } from "../components/common";
import { useDaemon } from "../state/daemon";
import { useLibrary } from "../state/library";
import { loadEngine, type BrowserCodec, type StreamEngine } from "../stream/engine";

/** The stream settings, remembered in this browser. */
export interface PlaySettings {
  /** "screen" (this display's size) or "WIDTHxHEIGHT". */
  resolution: string;
  fps: number;
  bitrateMbps: number;
  codec: BrowserCodec | "auto";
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
  hdr: false,
  audioChannels: 2,
  fullscreen: true,
  stats: false,
  controller: false,
  rawMouse: true,
};

const STORAGE_KEY = "pyroshine-play";

/** Codecs the menu offers. Chromium refuses Pixelforge's AV1 key frames ("marked as type key but
 * wasn't a key frame"), though dav1d and Moonlight decode them, so AV1 is not offered until that is
 * understood; Automatic chooses HEVC or H.264 first anyway. */
export function offeredCodecs(decodable: BrowserCodec[]): BrowserCodec[] {
  return decodable.filter((codec) => codec !== "av1");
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

function saveSettings(settings: PlaySettings) {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(settings));
  } catch {
    /* Private mode: the settings last for this page only. */
  }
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

export function PlayPage() {
  const daemon = useDaemon();
  const library = useLibrary(daemon.connected);
  const [engine, setEngine] = useState<StreamEngine | null>(null);
  const [engineError, setEngineError] = useState<string | null>(null);
  const [codecs, setCodecs] = useState<BrowserCodec[]>([]);
  const [hdrProblem, setHdrProblem] = useState<string | null>(null);
  const [settings, setSettingsState] = useState<PlaySettings>(() => loadSettings(localStorageOrNull()));
  const [ended, setEnded] = useState<{ message: string; failed: boolean } | null>(null);

  useEffect(() => {
    let live = true;
    loadEngine()
      .then(async (loaded) => {
        const [decodable, problem] = await Promise.all([loaded.decodableCodecs(), loaded.hdrProblem()]);
        if (!live) return;
        setEngine(loaded);
        setCodecs(offeredCodecs(decodable));
        setHdrProblem(problem);
      })
      .catch((error) => live && setEngineError(errorMessage(error)));
    return () => {
      live = false;
    };
  }, []);

  const setSettings = (change: Partial<PlaySettings>) => {
    setSettingsState((previous) => {
      const next = { ...previous, ...change };
      saveSettings(next);
      return next;
    });
  };

  const missing = engine?.missingFeatures() ?? null;
  const serverHdr = daemon.server?.capabilities.hdr_advertised ?? false;
  const speakers = engine?.speakerChannels() ?? 2;
  const session = daemon.session?.session ?? null;
  const phase = daemon.session?.phase ?? "idle";
  const applications = useMemo(
    () =>
      (library.snapshot?.applications ?? [])
        .filter((application) => application.offered)
        .sort((a, b) => a.title.localeCompare(b.title)),
    [library.snapshot],
  );

  const play = (applicationId: number | null, title: string) => {
    if (!engine) return;
    setEnded(null);
    const size = streamSize(settings.resolution, {
      width: window.screen.width,
      height: window.screen.height,
      ratio: window.devicePixelRatio || 1,
    });
    // In this click: the engine starts audio and full screen in the user gesture.
    engine.open({
      applicationId,
      title,
      ...size,
      fps: settings.fps,
      bitrateKbps: Math.round(settings.bitrateMbps * 1000),
      audioChannels: Math.min(settings.audioChannels, Math.max(2, speakers)),
      hdr: settings.hdr && serverHdr && !hdrProblem,
      codec: settings.codec === "auto" || !codecs.includes(settings.codec) ? undefined : settings.codec,
      rawMouse: settings.rawMouse,
      fullscreen: settings.fullscreen,
      stats: settings.stats,
      controller: settings.controller,
      requestToken: () => api.streamToken(),
      onClose: (message, failed) => setEnded({ message, failed }),
    });
  };

  const ready = engine !== null && missing === null && codecs.length > 0;
  const resumable = session !== null && (phase === "client_disconnected" || phase === "reconnecting");

  return (
    <Box>
      <PageHeader
        title="Play"
        subtitle="Stream an application to this browser. Moonlight clients can take the stream over, and this browser can join a session whose client left."
      />
      <Stack spacing={2}>
        {engineError && <Alert severity="error">The stream engine did not load: {engineError}</Alert>}
        {missing && <Alert severity="warning">{missing}</Alert>}
        {engine && !missing && codecs.length === 0 && (
          <Alert severity="warning">This browser decodes none of the video codecs. Check that hardware decoding is on.</Alert>
        )}
        {ended && (
          <Alert severity={ended.failed ? "error" : "info"} onClose={() => setEnded(null)}>
            {ended.message}
          </Alert>
        )}

        {session && (
          <Alert
            severity={resumable ? "info" : "warning"}
            action={
              <Button
                color="inherit"
                startIcon={<PlayArrow />}
                disabled={!ready || !resumable}
                onClick={() => play(null, session.application.title)}
              >
                Resume here
              </Button>
            }
          >
            <AlertTitle>{session.application.title} is running</AlertTitle>
            {resumable
              ? "Its client left: resume it in this browser."
              : "Another device streams it now. End that stream, or the session, to play here."}
          </Alert>
        )}

        <Card variant="outlined">
          <CardContent>
            <Typography variant="h6" component="h2" sx={{ mb: 2 }}>
              Stream settings
            </Typography>
            <Box sx={{ display: "grid", gap: 2, gridTemplateColumns: "repeat(auto-fill, minmax(200px, 1fr))" }}>
              <TextField
                select
                label="Resolution"
                value={settings.resolution}
                onChange={(event) => setSettings({ resolution: event.target.value })}
              >
                <MenuItem value="screen">This screen</MenuItem>
                {RESOLUTIONS.map((resolution) => (
                  <MenuItem key={resolution} value={resolution}>
                    {resolution.replace("x", " × ")}
                  </MenuItem>
                ))}
              </TextField>
              <TextField
                select
                label="Frame rate"
                value={settings.fps}
                onChange={(event) => setSettings({ fps: Number(event.target.value) })}
              >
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
                onChange={(event) => {
                  const value = Number(event.target.value);
                  if (Number.isFinite(value) && value > 0) setSettings({ bitrateMbps: Math.min(500, value) });
                }}
              />
              <TextField
                select
                label="Video codec"
                value={settings.codec === "auto" || codecs.includes(settings.codec) ? settings.codec : "auto"}
                onChange={(event) => setSettings({ codec: event.target.value as PlaySettings["codec"] })}
              >
                <MenuItem value="auto">Automatic</MenuItem>
                {codecs.map((codec) => (
                  <MenuItem key={codec} value={codec}>
                    {engine?.CODEC_NAMES[codec] ?? codec}
                  </MenuItem>
                ))}
              </TextField>
              <TextField
                select
                label="Audio"
                value={settings.audioChannels}
                onChange={(event) => setSettings({ audioChannels: Number(event.target.value) })}
              >
                <MenuItem value={2}>Stereo</MenuItem>
                <MenuItem value={6} disabled={speakers < 6}>
                  5.1 surround
                </MenuItem>
                <MenuItem value={8} disabled={speakers < 8}>
                  7.1 surround
                </MenuItem>
              </TextField>
            </Box>
            <Stack direction="row" sx={{ mt: 1, flexWrap: "wrap", columnGap: 2 }}>
              <FormControlLabel
                control={
                  <Switch
                    checked={settings.hdr && serverHdr && !hdrProblem}
                    disabled={!serverHdr || hdrProblem !== null}
                    onChange={(event) => setSettings({ hdr: event.target.checked })}
                  />
                }
                label={
                  !serverHdr
                    ? "HDR (this computer does not offer HDR)"
                    : hdrProblem
                      ? `HDR (${hdrProblem})`
                      : "HDR"
                }
              />
              <FormControlLabel
                control={
                  <Switch checked={settings.fullscreen} onChange={(event) => setSettings({ fullscreen: event.target.checked })} />
                }
                label="Full screen"
              />
              <FormControlLabel
                control={
                  <Switch checked={settings.controller} onChange={(event) => setSettings({ controller: event.target.checked })} />
                }
                label="On-screen controller"
              />
              <FormControlLabel
                control={<Switch checked={settings.stats} onChange={(event) => setSettings({ stats: event.target.checked })} />}
                label="Statistics"
              />
              <FormControlLabel
                control={
                  <Switch checked={settings.rawMouse} onChange={(event) => setSettings({ rawMouse: event.target.checked })} />
                }
                label="Raw mouse motion"
              />
            </Stack>
          </CardContent>
        </Card>

        {library.error && <Alert severity="error">{library.error.message}</Alert>}
        <Box sx={{ display: "grid", gap: 2, gridTemplateColumns: "repeat(auto-fill, minmax(170px, 1fr))" }}>
          {applications.map((application) => (
            <ApplicationCard
              key={application.key}
              application={application}
              version={library.snapshot?.generation ?? 0}
              disabled={!ready || session !== null}
              onPlay={() => play(application.id, application.title)}
            />
          ))}
        </Box>
        {session !== null && applications.length > 0 && (
          <Typography variant="body2" color="text.secondary">
            End the running session to start another application.
          </Typography>
        )}
      </Stack>
    </Box>
  );
}

function ApplicationCard({
  application,
  version,
  disabled,
  onPlay,
}: {
  application: LibraryApplication;
  version: number;
  disabled: boolean;
  onPlay: () => void;
}) {
  return (
    <Card variant="outlined">
      <CardActionArea disabled={disabled} onClick={onPlay} aria-label={`Play ${application.title}`}>
        {application.artwork && (
          <CardMedia
            component="img"
            image={artworkUrl(application.key, version)}
            alt=""
            sx={{ aspectRatio: "2 / 3", objectFit: "cover" }}
          />
        )}
        <CardContent sx={{ display: "flex", alignItems: "center", gap: 1, py: 1.5 }}>
          <PlayArrow fontSize="small" color={disabled ? "disabled" : "primary"} />
          <Typography variant="body2" sx={{ overflowWrap: "anywhere" }}>
            {application.title}
          </Typography>
        </CardContent>
      </CardActionArea>
    </Card>
  );
}
