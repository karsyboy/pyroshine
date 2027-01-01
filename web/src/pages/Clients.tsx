import { Fragment, useEffect, useId, useRef, useState } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Card from "@mui/material/Card";
import CardContent from "@mui/material/CardContent";
import Chip from "@mui/material/Chip";
import Collapse from "@mui/material/Collapse";
import Divider from "@mui/material/Divider";
import FormControlLabel from "@mui/material/FormControlLabel";
import IconButton from "@mui/material/IconButton";
import InputAdornment from "@mui/material/InputAdornment";
import Link from "@mui/material/Link";
import LinearProgress from "@mui/material/LinearProgress";
import ListItemIcon from "@mui/material/ListItemIcon";
import Menu from "@mui/material/Menu";
import MenuItem from "@mui/material/MenuItem";
import Stack from "@mui/material/Stack";
import Switch from "@mui/material/Switch";
import TextField from "@mui/material/TextField";
import ToggleButton from "@mui/material/ToggleButton";
import ToggleButtonGroup from "@mui/material/ToggleButtonGroup";
import Tooltip from "@mui/material/Tooltip";
import Typography from "@mui/material/Typography";
import Check from "@mui/icons-material/Check";
import Close from "@mui/icons-material/Close";
import DeleteOutline from "@mui/icons-material/DeleteOutlineOutlined";
import EditOutlined from "@mui/icons-material/EditOutlined";
import LockOutlined from "@mui/icons-material/LockOutlined";
import TuneOutlined from "@mui/icons-material/TuneOutlined";
import Fingerprint from "@mui/icons-material/Fingerprint";
import Devices from "@mui/icons-material/Devices";
import DesktopWindowsOutlined from "@mui/icons-material/DesktopWindowsOutlined";
import SmartphoneOutlined from "@mui/icons-material/SmartphoneOutlined";
import TabletOutlined from "@mui/icons-material/TabletOutlined";
import TvOutlined from "@mui/icons-material/TvOutlined";
import SportsEsportsOutlined from "@mui/icons-material/SportsEsportsOutlined";
import QrCode2 from "@mui/icons-material/QrCode2";
import PhonelinkLock from "@mui/icons-material/PhonelinkLock";
import { encode } from "uqr";
import { api, errorKind, errorMessage } from "../api/client";
import type { ClientDevice, ClientFamilyPreference, ClientPermissions, ClientProfile, ClientSettings, DisplayLuminance, EffectiveClientProfile, Profile, ProfilesSnapshot, PairedClient, PairingLink, PendingPairing } from "../api/types";
import { ConfirmDialog, PageHeader } from "../components/common";
import { ProfileBadge } from "../components/ProfileParts";
import { comesWithMain, profilesOf, faceOf, hasMainProfile, hasNothing, list, MAIN_PROFILE, namedProfilesOf } from "../state/profiles";
import { useDaemon, useNow } from "../state/daemon";
import { fingerprint, relative } from "../util/format";

/// Remember when each request's approval window closes, from the first
/// snapshot that reported it.
function useDeadlines(requests: PendingPairing[]): Map<string, number> {
  const deadlines = useRef(new Map<string, number>());
  for (const request of requests) {
    if (!deadlines.current.has(request.request)) {
      deadlines.current.set(request.request, Date.now() + request.approval_expires_in_ms);
    }
  }
  return deadlines.current;
}

/// One pending request. Its form state lives in this component, keyed by the
/// request token: a request that replaces it is a new card with an empty form,
/// so a PIN typed for one request can never be submitted for another.
function PendingCard({ request, deadline, focused }: { request: PendingPairing; deadline: number; focused: boolean }) {
  const daemon = useDaemon();
  const now = useNow();
  const [pin, setPin] = useState("");
  const [label, setLabel] = useState("");
  const [device, setDevice] = useState<ClientDevice | null>(null);
  const [family, setFamily] = useState<ClientFamilyPreference>("auto");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const remaining = Math.max(0, deadline - now);
  const expired = remaining === 0 && !request.approved;
  const pinValid = /^\d{4,16}$/.test(pin);

  const approve = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.approvePairing(request.client_id, request.request, pin, label, device, family);
    } catch (e) {
      setError(errorMessage(e));
      if (errorKind(e) === "not_found") daemon.notify("warning", errorMessage(e));
    } finally {
      setBusy(false);
    }
  };
  const reject = async () => {
    setBusy(true);
    try {
      await api.rejectPairing(request.client_id, request.request);
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Card sx={{ borderColor: focused ? "primary.main" : undefined, borderWidth: focused ? 2 : 1 }}>
      {request.approved && <LinearProgress />}
      <CardContent sx={{ p: 3 }}>
        <Stack direction={{ xs: "column", md: "row" }} sx={{ gap: 3 }}>
          <Stack sx={{ gap: 1, flex: 1, minWidth: 0 }}>
            <Stack direction="row" sx={{ alignItems: "center", gap: 1 }}>
              <PhonelinkLock color="primary" />
              <Typography variant="h6">Pairing request from {request.name ?? request.requester}</Typography>
            </Stack>
            <Stack direction="row" sx={{ alignItems: "center", gap: 1, color: "text.secondary" }}>
              <Fingerprint fontSize="small" />
              <Tooltip title={request.fingerprint ?? ""}>
                <Typography variant="body2" sx={{ fontFamily: "monospace" }}>
                  {fingerprint(request.fingerprint)}
                </Typography>
              </Tooltip>
            </Stack>
            <Typography variant="body2" color="text.secondary">
              {request.name && `${request.requester} · `}Client ID {request.client_id} · received{" "}
              {relative(request.received_at_ms, now)}
            </Typography>
            <Typography variant="body2" color="text.secondary">
              {request.name ? "Any device can use any name." : "Moonlight does not send a device name."} Check the address
              before approving, and only enter a PIN that a client you are pairing right now shows.
            </Typography>
          </Stack>

          <Stack sx={{ gap: 1.5, width: { md: 340 } }}>
            {request.approved ? (
              <Alert severity="info">PIN entered. Waiting for Moonlight to finish pairing…</Alert>
            ) : expired ? (
              <Alert severity="warning">This request expired. Start pairing again in Moonlight.</Alert>
            ) : (
              <>
                <TextField
                  label="PIN shown in Moonlight"
                  value={pin}
                  autoFocus={focused}
                  onChange={(event) => setPin(event.target.value.replace(/\D/g, "").slice(0, 16))}
                  onKeyDown={(event) => {
                    if (event.key === "Enter" && pinValid && !busy) void approve();
                  }}
                  slotProps={{
                    htmlInput: { inputMode: "numeric", autoComplete: "off", "aria-describedby": `expiry-${request.request}` },
                  }}
                  sx={{ "& input": { fontSize: 22, letterSpacing: 6, fontFamily: "monospace" } }}
                />
                <TextField
                  label="Name this client (optional)"
                  value={label}
                  onChange={(event) => setLabel(event.target.value.slice(0, 64))}
                  placeholder={request.name ?? "Living room TV"}
                />
                <DevicePicker device={device} disabled={busy} onChange={setDevice} />
                <FamilyField family={family} disabled={busy} onChange={setFamily} />
                <Stack direction="row" sx={{ gap: 1 }}>
                  <Button variant="contained" startIcon={<Check />} disabled={!pinValid || busy} onClick={() => void approve()} sx={{ flex: 1 }}>
                    Pair
                  </Button>
                  <Button variant="outlined" color="inherit" startIcon={<Close />} disabled={busy} onClick={() => void reject()}>
                    Reject
                  </Button>
                </Stack>
                <Typography id={`expiry-${request.request}`} variant="caption" color="text.secondary">
                  Expires in {Math.floor(remaining / 60000)}:{String(Math.floor((remaining % 60000) / 1000)).padStart(2, "0")}
                </Typography>
              </>
            )}
            {error && <Alert severity="error">{error}</Alert>}
          </Stack>
        </Stack>
      </CardContent>
    </Card>
  );
}

/// `extra` ones are off for a new client.
const PERMISSIONS: { key: keyof ClientPermissions; label: string; help: string; extra?: true }[] = [
  { key: "launch", label: "Start applications", help: "It can always return to its own running session." },
  {
    key: "other_sessions",
    label: "Use other devices' sessions",
    help: "End, replace or take over what another device is playing.",
  },
  { key: "keyboard", label: "Keyboard", help: "Keys and typed text." },
  { key: "pointer", label: "Mouse, touch and pen", help: "Everything that moves or clicks the pointer." },
  { key: "controllers", label: "Controllers", help: "After turning this on, reconnect the stream or the controller." },
  { key: "microphone", label: "Microphone", help: "Send its microphone to this PC." },
  {
    key: "power",
    label: "Sleep, restart and shut down",
    help: "While nothing is running. Needs a one-time setup on this PC, see the Tips guide.",
    extra: true,
  },
  {
    key: "approve_devices",
    label: "Approve new devices",
    help: "Let another device pair by entering the PIN it shows.",
    extra: true,
  },
  {
    key: "commands",
    label: "Run PC commands",
    help: "The commands named in Settings, General.",
    extra: true,
  },
  {
    key: "clipboard",
    label: "Clipboard",
    help: "Copy and paste between the device and the game. Also turn on Clipboard sync in Nightjar.",
    extra: true,
  },
];

/// What one client may do. Each switch saves at once and applies to a running stream.
export function PermissionsPanel({ client }: { client: PairedClient }) {
  const daemon = useDaemon();
  const [busy, setBusy] = useState(false);

  const change = async (key: keyof ClientPermissions, allowed: boolean) => {
    setBusy(true);
    try {
      await api.setClientPermissions(client.fingerprint, { ...client.permissions, [key]: allowed });
    } catch (e) {
      daemon.notify("error", errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Box sx={{ display: "grid", gridTemplateColumns: { xs: "1fr", md: "1fr 1fr" }, columnGap: 3, rowGap: 1, pt: 2, pl: { md: 5 } }}>
      {PERMISSIONS.map(({ key, label, help }) => (
        <FormControlLabel
          key={key}
          sx={{ alignItems: "flex-start", mr: 0 }}
          control={
            <Switch checked={client.permissions[key]} disabled={busy} onChange={(event) => void change(key, event.target.checked)} />
          }
          label={
            <Box sx={{ pt: 0.75 }}>
              <Typography variant="body2">{label}</Typography>
              <Typography variant="caption" color="text.secondary">
                {help}
              </Typography>
            </Box>
          }
        />
      ))}
    </Box>
  );
}

type SwitchedSetting = "adaptive_bitrate" | "night_mode" | "headphone_surround";

const SWITCHED_SETTINGS: Record<SwitchedSetting, { label: string; help: string }> = {
  adaptive_bitrate: { label: "Adapt the bitrate to the network", help: "For Nightjar. Lowers the bitrate while the connection cannot keep up." },
  night_mode: { label: "Night mode", help: "Brings quiet sounds up and loud ones down." },
  headphone_surround: { label: "Headphone surround", help: "For stereo streams: places a game's 7.1 sound around the listener." },
};

/// A number that is saved when the field is left or Enter is pressed. Empty is `null`.
function NumberSetting({
  label,
  help,
  unit,
  value,
  bounds,
  optional,
  placeholder = "No limit",
  size,
  disabled,
  onSave,
}: {
  label: string;
  help?: string;
  unit: string;
  value: number | null;
  bounds: [number, number];
  optional?: boolean;
  placeholder?: string;
  size?: "small";
  disabled: boolean;
  onSave: (value: number | null) => void;
}) {
  const [text, setText] = useState(value === null ? "" : String(value));
  const [saved, setSaved] = useState(value);
  if (value !== saved) {
    setSaved(value);
    setText(value === null ? "" : String(value));
  }
  const parsed = text.trim() === "" ? null : Number(text);
  const invalid = parsed === null ? !optional : !(parsed >= bounds[0] && parsed <= bounds[1]);
  const save = () => {
    if (!disabled && !invalid && parsed !== value) onSave(parsed);
  };
  return (
    <TextField
      type="number"
      size={size}
      label={label}
      value={text}
      disabled={disabled}
      error={invalid}
      placeholder={optional ? placeholder : undefined}
      helperText={invalid ? `Between ${bounds[0]} and ${bounds[1]}` : help}
      onChange={(event) => setText(event.target.value)}
      onBlur={save}
      onKeyDown={(event) => {
        if (event.key === "Enter") save();
      }}
      slotProps={{
        inputLabel: { shrink: true },
        htmlInput: { min: bounds[0], max: bounds[1], step: "any" },
        input: { endAdornment: <InputAdornment position="end">{unit}</InputAdornment> },
      }}
    />
  );
}

const familyLabels = {
  auto: "Automatic",
  mac_enhanced: "Moonlight macOS Enhanced",
  qt_v_plus: "Moonlight V+ for PC",
  moonlight_apple: "Moonlight iOS/tvOS",
  void_link: "VoidLink",
  nightjar: "Nightjar",
} satisfies Record<ClientProfile["family"], string>;

const compatibilityLabels = {
  auto: "Automatic",
  standard: "Standard",
  foundation: "Foundation Sunshine",
} satisfies Record<ClientProfile["compatibility"], string>;

const sourceLabels = {
  manual: "manual",
  detected: "detected at authorization",
  unknown: "no family hint",
  conflicting: "conflicting family hints",
} satisfies Record<EffectiveClientProfile["family_source"], string>;

const autoHdrFields = [
  ["peak_nits", "Peak", 100, 10000, "nit"],
  ["sdr_white_nits", "SDR white", 80, 500, "nit"],
  ["middle_gray_nits", "Middle gray", 1, 200, "nit"],
  ["intensity_percent", "Intensity", 0, 100, "%"],
  ["contrast_percent", "Contrast", 50, 200, "%"],
  ["saturation_percent", "Saturation", 0, 200, "%"],
] as const;

const luminanceFields = [
  ["min_nits", "Minimum"],
  ["max_nits", "Peak"],
  ["max_average_nits", "Max average"],
] as const;

const luminanceSources = { manual: "Manual", client: "Client", host: "Host reference" };

function describeLuminance(limits: DisplayLuminance) {
  return `${limits.min_nits}–${limits.max_nits} nit · ${limits.max_average_nits} nit max average`;
}

// Generic is the display choice for profiles without a saved device type.
const defaultProfile: ClientProfile = { family: "auto", compatibility: "auto" };
const devices = {
  generic: { label: "Generic", Icon: Devices },
  pc: { label: "PC", Icon: DesktopWindowsOutlined },
  smartphone: { label: "Smartphone", Icon: SmartphoneOutlined },
  tablet: { label: "Tablet", Icon: TabletOutlined },
  console: { label: "Console", Icon: SportsEsportsOutlined },
  tv: { label: "TV", Icon: TvOutlined },
} satisfies Record<ClientDevice | "generic", { label: string; Icon: typeof Devices }>;

function DevicePicker({ device, disabled, onChange }: {
  device: ClientDevice | null;
  disabled: boolean;
  onChange: (device: ClientDevice | null) => void;
}) {
  return (
    <Stack sx={{ gap: 0.5, alignItems: "flex-start" }}>
      <Typography variant="caption" color="text.secondary">Device type</Typography>
      <ToggleButtonGroup size="small" exclusive value={device ?? "generic"} disabled={disabled}
        sx={{
          display: "grid",
          gridTemplateColumns: "repeat(6, minmax(0, 1fr))",
          "@media (max-width: 375px)": { gridTemplateColumns: "repeat(3, minmax(0, 1fr))" },
        }}
        onChange={(_, value: ClientDevice | "generic" | null) => {
          if (value !== null) onChange(value === "generic" ? null : value);
        }} aria-label="Device type">
        {Object.entries(devices).map(([value, { label, Icon }]) => (
          <ToggleButton key={value} value={value} aria-label={label} title={label}>
            <Icon fontSize="small" />
          </ToggleButton>
        ))}
      </ToggleButtonGroup>
    </Stack>
  );
}

function FamilyField({ family, disabled, onChange }: {
  family: ClientFamilyPreference;
  disabled: boolean;
  onChange: (family: ClientFamilyPreference) => void;
}) {
  return (
    <TextField
      select
      label="Family"
      value={family}
      disabled={disabled}
      helperText="Automatic uses client hints when starting or resuming a Game Mode session. Select the family explicitly if you know it so its compatibility defaults can apply."
      onChange={(event) => onChange(event.target.value as ClientFamilyPreference)}
    >
      {Object.entries(familyLabels).map(([value, label]) => <MenuItem key={value} value={value}>{label}</MenuItem>)}
    </TextField>
  );
}

const numericOverrideGrid = {
  display: "grid",
  gridTemplateColumns: { xs: "repeat(2, minmax(0, 1fr))", lg: "repeat(3, minmax(0, 1fr))" },
  gap: 1.5,
};

function luminanceProblem(limits: DisplayLuminance): string | null {
  if (!(limits.min_nits >= 0 && limits.min_nits <= 100)) return "Minimum must be between 0 and 100 nit.";
  if (!(limits.max_nits >= 1 && limits.max_nits <= 10000)) return "Peak must be between 1 and 10,000 nit.";
  if (!(limits.max_average_nits >= Math.max(1, limits.min_nits) && limits.max_average_nits <= limits.max_nits)) {
    return "Max average must be at least 1 nit and between minimum and peak.";
  }
  return null;
}

function LuminanceFields({ luminance, disabled, save }: {
  luminance?: DisplayLuminance | null;
  disabled: boolean;
  save: (limits: DisplayLuminance | null) => Promise<boolean>;
}) {
  const values = {
    min_nits: luminance?.min_nits.toString() ?? "",
    max_nits: luminance?.max_nits.toString() ?? "",
    max_average_nits: luminance?.max_average_nits.toString() ?? "",
  };
  const [manual, setManual] = useState(Boolean(luminance));
  const [limits, setLimits] = useState(values);
  const [checked, setChecked] = useState(false);
  const helpId = useId();
  const dirty = luminanceFields.some(([key]) => limits[key] !== values[key]);
  const nits = {
    min_nits: Number(limits.min_nits),
    max_nits: Number(limits.max_nits),
    max_average_nits: Number(limits.max_average_nits),
  };
  const incomplete = luminanceFields.some(([key]) => limits[key] === "");
  const problem = incomplete ? "Enter all three values." : luminanceProblem(nits);
  const error = manual && checked && dirty ? problem : null;

  const saveLimits = () => {
    if (disabled || !manual || !dirty) return;
    if (problem) {
      setChecked(true);
      return;
    }
    if (luminance && luminanceFields.every(([key]) => nits[key] === luminance[key])) return;
    void save(nits);
  };

  return (
    <Stack sx={{ gap: 1.5 }}>
      <TextField
        select
        label="HDR display luminance"
        value={manual ? "manual" : "auto"}
        disabled={disabled}
        onChange={async (event) => {
          if (event.target.value === "manual") setManual(true);
          else if (!luminance || await save(null)) {
            setManual(false);
            setChecked(false);
            setLimits({ min_nits: "", max_nits: "", max_average_nits: "" });
          }
        }}
        helperText="Applies to Game Mode PQ on next launch or resume."
      >
        <MenuItem value="auto">Automatic</MenuItem>
        <MenuItem value="manual">Manual</MenuItem>
      </TextField>
      <Box
        role="group"
        aria-label="Manual display luminance"
        onBlur={(event) => {
          if (!event.currentTarget.contains(event.relatedTarget)) saveLimits();
        }}
        onKeyDown={(event) => {
          if (event.key === "Enter") {
            event.preventDefault();
            saveLimits();
          }
        }}
        sx={{ ...numericOverrideGrid, "& > :last-child": { gridColumn: { xs: "1 / -1", lg: "auto" } } }}
      >
        {luminanceFields.map(([key, label]) => (
          <TextField
            key={key}
            label={label}
            type="number"
            size="small"
            required={manual}
            value={limits[key]}
            disabled={disabled || !manual}
            onChange={(event) => setLimits({ ...limits, [key]: event.target.value })}
            slotProps={{
              inputLabel: { shrink: true },
              htmlInput: { step: "any", "aria-describedby": helpId },
              input: { endAdornment: <InputAdornment position="end">nit</InputAdornment> },
            }}
          />
        ))}
      </Box>
      <Typography id={helpId} variant="caption" color={error ? "error" : "text.secondary"} aria-live="polite">
        {error ?? "A valid set of values saves when you leave these fields or press Enter."}
      </Typography>
    </Stack>
  );
}

const settingsGrid = {
  display: "grid",
  gridTemplateColumns: { xs: "minmax(0, 1fr)", sm: "repeat(2, minmax(0, 1fr))" },
  gap: { xs: 2, sm: 2.5 },
  alignItems: "start",
};

function ClientWorkaround({ label, help, checked, disabled, onChange }: {
  label: string;
  help: string;
  checked: boolean;
  disabled: boolean;
  onChange: (checked: boolean) => void;
}) {
  const helpId = useId();
  return (
    <Stack component="label" direction="row" sx={{ alignItems: "center", gap: 2 }}>
      <Box component="span" sx={{ flex: 1, minWidth: 0 }}>
        <Typography component="span" variant="subtitle2" sx={{ display: "block" }}>{label}</Typography>
        <Typography component="span" id={helpId} variant="body2" color="text.secondary" sx={{ display: "block", mt: 0.25 }}>
          {help}
        </Typography>
      </Box>
      <Switch
        checked={checked}
        disabled={disabled}
        onChange={(event) => onChange(event.target.checked)}
        slotProps={{ input: { "aria-label": label, "aria-describedby": helpId } }}
        sx={{ flexShrink: 0 }}
      />
    </Stack>
  );
}

/// How one client's streams differ from the settings. Each change saves at once.
export function ClientSettingsPanel({ client, busy, change }: {
  client: PairedClient;
  busy: boolean;
  change: (changes: Partial<ClientSettings>) => Promise<boolean>;
}) {
  const { settings } = client;
  const limit = settings.frame_limit;
  const fixedFps = typeof limit === "object" ? limit?.fps : undefined;
  const profile = settings.stream_profile ?? defaultProfile;
  const changeProfile = (changes: Partial<ClientProfile>) => change({ stream_profile: { ...profile, ...changes } });

  const switchedSetting = (key: SwitchedSetting) => (
    <TextField
      key={key}
      select
      label={SWITCHED_SETTINGS[key].label}
      helperText={SWITCHED_SETTINGS[key].help}
      disabled={busy}
      value={settings[key] === null ? "default" : settings[key] ? "on" : "off"}
      onChange={(event) => void change({ [key]: event.target.value === "default" ? null : event.target.value === "on" })}
    >
      <MenuItem value="default">PC default</MenuItem>
      <MenuItem value="on">On</MenuItem>
      <MenuItem value="off">Off</MenuItem>
    </TextField>
  );

  return (
    <Stack sx={{ pt: 2.5, pl: { md: 5 }, gap: 2.5 }}>
      <Typography variant="body2" color="text.secondary">
        These apply from the next connection. What the device itself chooses comes first, except above the highest bitrate.
      </Typography>
      <Box sx={settingsGrid}>
        <FamilyField family={profile.family} disabled={busy} onChange={(family) => void changeProfile({ family })} />
        <TextField
          select
          label="Compatibility"
          value={profile.compatibility}
          disabled={busy}
          helperText="Automatic uses Foundation Sunshine for Moonlight macOS Enhanced, Moonlight V+ for PC and VoidLink when selected as the family."
          onChange={(event) => void changeProfile({ compatibility: event.target.value as ClientProfile["compatibility"] })}
        >
          {Object.entries(compatibilityLabels).map(([value, label]) => <MenuItem key={value} value={value}>{label}</MenuItem>)}
        </TextField>
        <ClientWorkaround
          label="Cursor in video"
          help="Game Mode draws the pointer in the stream. Nightjar's Automatic mouse mode becomes unavailable."
          disabled={busy}
          checked={Boolean(profile.cursor_in_video)}
          onChange={(checked) => void changeProfile({ cursor_in_video: checked })}
        />
        <ClientWorkaround
          label="Apple GameController Share and Options workaround"
          help="For PlayStation controllers when Share seems stuck or Options opens the Home menu."
          disabled={busy}
          checked={profile.moonlight_tvos_workaround ?? client.legacy_moonlight_tvos_workaround ?? false}
          onChange={(checked) => void changeProfile({ moonlight_tvos_workaround: checked })}
        />
      </Box>
      <Divider />
      <Box sx={settingsGrid}>
        <NumberSetting
          label="Highest bitrate"
          help="Leave empty for no limit. PyroWave needs a high one."
          unit="Mb/s"
          value={settings.max_bitrate_kbps === null ? null : settings.max_bitrate_kbps / 1000}
          bounds={[0.5, 4000]}
          optional
          disabled={busy}
          onSave={(value) => void change({ max_bitrate_kbps: value === null ? null : Math.round(value * 1000) })}
        />
        {switchedSetting("adaptive_bitrate")}
        <TextField
          select
          label="Frame limit"
          helperText="For games it starts, unless the game has a limit of its own."
          disabled={busy}
          value={limit === null ? "default" : typeof limit === "string" ? limit : "fps"}
          onChange={(event) => {
            const value = event.target.value;
            void change({ frame_limit: value === "default" ? null : value === "fps" ? { fps: 60 } : (value as "off" | "stream") });
          }}
        >
          <MenuItem value="default">PC default</MenuItem>
          <MenuItem value="off">Off</MenuItem>
          <MenuItem value="stream">The stream's frame rate</MenuItem>
          <MenuItem value="fps">A fixed frame rate</MenuItem>
        </TextField>
        <NumberSetting
          label="Frames per second"
          help="Available with a fixed frame rate."
          unit="FPS"
          value={fixedFps ?? null}
          bounds={[10, 1000]}
          optional={fixedFps === undefined}
          placeholder=""
          disabled={busy || fixedFps === undefined}
          onSave={(fps) => fps !== null && void change({ frame_limit: { fps: Math.round(fps) } })}
        />
        {switchedSetting("night_mode")}
        {switchedSetting("headphone_surround")}
      </Box>
      <Divider />
      <Box sx={settingsGrid}>
        <LuminanceFields key={JSON.stringify(profile.luminance ?? null)} luminance={profile.luminance}
          disabled={busy} save={(luminance) => changeProfile({ luminance })} />
        <Stack sx={{ gap: 1.5 }}>
          <TextField
            select
            label="Auto HDR permission"
            value={profile.auto_hdr_veto ? "block" : "allow"}
            disabled={busy}
            onChange={(event) => void changeProfile({ auto_hdr_veto: event.target.value === "block" })}
            helperText="Applies at next launch or resume."
          >
            <MenuItem value="allow">Follow application setting</MenuItem>
            <MenuItem value="block">Block SDR expansion</MenuItem>
          </TextField>
          <Box role="group" aria-label="Auto HDR overrides" sx={numericOverrideGrid}>
            {autoHdrFields.map(([key, label, min, max, unit]) => (
              <NumberSetting
                key={key}
                label={label}
                unit={unit}
                value={profile.auto_hdr_tuning?.[key] ?? null}
                bounds={[min, max]}
                size="small"
                optional
                placeholder="Inherit"
                disabled={busy || Boolean(profile.auto_hdr_veto)}
                onSave={(value) => {
                  const tuning = { ...profile.auto_hdr_tuning };
                  if (value === null) delete tuning[key];
                  else tuning[key] = Math.round(value);
                  void changeProfile({ auto_hdr_tuning: Object.keys(tuning).length ? tuning : null });
                }}
              />
            ))}
          </Box>
          <Typography variant="caption" color="text.secondary">
            Leave an override blank to inherit the application or global value.
          </Typography>
        </Stack>
      </Box>
    </Stack>
  );
}

/// Which profiles a device has, with the way to the page that changes that. Nothing on a PC without profiles.
export function ClientProfiles({ client, snapshot }: { client: PairedClient; snapshot: ProfilesSnapshot | null }) {
  const nothing = hasNothing(client);
  const profiles = snapshot?.profiles ?? [];
  if (profiles.length === 0 && !nothing) return null;
  const named = namedProfilesOf(client, profiles);
  return (
    <Typography variant="body2" sx={{ mt: 0.75, overflowWrap: "anywhere" }}>
      {nothing ? "No profile: it is offered nothing" : named.length === 1 ? "Profile: " : "Profiles: "}
      {named.map(({ id, label }, index) => (
        <Fragment key={id}>
          {index > 0 && (index === named.length - 1 ? " and " : ", ")}
          <Box component="span" sx={{ display: "inline-flex", alignItems: "center", gap: 0.5, verticalAlign: "bottom" }}>
            <ProfileBadge profile={faceOf(id, snapshot)} size={18} />
            <span>{label}</span>
          </Box>
        </Fragment>
      ))}{" "}
      ·{" "}
      <Link href="#/profiles" aria-label="Change on the Profiles page">
        Change
      </Link>
    </Typography>
  );
}

/// What revoking a device does with its profiles. Nothing for one that has only the Main profile anyway.
export function RevokedProfiles({ client, profiles }: { client: PairedClient; profiles: Profile[] }) {
  const own = profilesOf(client, profiles).filter((name) => name !== MAIN_PROFILE);
  if (own.length === 0 && !hasNothing(client)) return null;
  // Its other settings are forgotten too, so Desktop Mode is on again.
  const main = hasMainProfile(client) ? "only the Main profile" : `the Main profile, with ${comesWithMain([])}, and Desktop Mode`;
  const again = `if it pairs again, it has ${main}, until you choose others.`;
  return (
    <Box sx={{ mt: 1.5, overflowWrap: "anywhere" }}>
      {own.length === 0
        ? `I${again.slice(1)}`
        : `It also loses the ${own.length === 1 ? "profile" : "profiles"} that you gave it (${list(own)}): ${again} What is in ${own.length === 1 ? "that profile" : "those profiles"} stays on this PC.`}
    </Box>
  );
}

/// `opened`: a link asks for this client's settings.
function ClientRow({ client, opened }: { client: PairedClient; opened: boolean }) {
  const daemon = useDaemon();
  const now = useNow(15000);
  const [editing, setEditing] = useState(false);
  const [label, setLabel] = useState(client.label ?? "");
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const [expanded, setExpanded] = useState<"permissions" | "settings" | null>(opened ? "settings" : null);
  const row = useRef<HTMLDivElement>(null);
  const [deviceMenu, setDeviceMenu] = useState<HTMLElement | null>(null);
  const deviceMenuId = useId();
  const [savingSettings, setSavingSettings] = useState(false);
  const settingsRequest = useRef(false);
  const [savedSettings, setSavedSettings] = useState<{ previous: ClientSettings; value: ClientSettings } | null>(null);
  const settings = savedSettings?.previous === client.settings ? savedSettings.value : client.settings;
  useEffect(() => {
    if (!opened) return;
    setExpanded("settings");
    row.current?.scrollIntoView({ block: "start" });
  }, [opened]);
  const toggle = (panel: "permissions" | "settings") => setExpanded(expanded === panel ? null : panel);
  const { profile: _last, profile_choices: _profiles, desktop_mode: _desktop, stream_profile: savedProfile, ...streams } = settings;
  const profile = savedProfile ?? defaultProfile;
  const authorized = client.authorized_profile;
  const device = profile.device ?? "generic";
  const { Icon: DeviceIcon, label: deviceLabel } = devices[device];
  const family = familyLabels[profile.family];
  const controllerDefault = client.legacy_moonlight_tvos_workaround ?? false;
  const changed = [
    ...Object.values(streams).map((value) => value != null),
    profile.family !== defaultProfile.family,
    profile.compatibility !== defaultProfile.compatibility,
    profile.cursor_in_video,
    (profile.moonlight_tvos_workaround ?? controllerDefault) !== controllerDefault,
    profile.luminance != null,
    profile.auto_hdr_veto,
    ...autoHdrFields.map(([key]) => profile.auto_hdr_tuning?.[key] != null),
  ].filter(Boolean).length;
  const limited = PERMISSIONS.filter(({ key, extra }) => !extra && !client.permissions[key]).length;
  const profiles = daemon.profiles?.profiles ?? [];
  const streaming = daemon.session?.phase !== "idle" && daemon.session?.phase !== undefined;

  const changeSettings = async (changes: Partial<ClientSettings>) => {
    if (settingsRequest.current) return false;
    settingsRequest.current = true;
    setSavingSettings(true);
    const value = { ...settings, ...changes };
    try {
      await api.setClientSettings(client.fingerprint, value);
      // Use the acknowledged settings until the next client snapshot arrives.
      setSavedSettings({ previous: client.settings, value });
      return true;
    } catch (e) {
      daemon.notify("error", errorMessage(e));
      return false;
    } finally {
      settingsRequest.current = false;
      setSavingSettings(false);
    }
  };

  const rename = async () => {
    try {
      await api.renameClient(client.fingerprint, label);
      setEditing(false);
    } catch (e) {
      daemon.notify("error", errorMessage(e));
    }
  };
  const revoke = async () => {
    setBusy(true);
    try {
      await api.revokeClient(client.fingerprint);
      daemon.notify("success", `${client.label ?? "Client"} can no longer connect.`);
      setConfirm(false);
    } catch (e) {
      daemon.notify("error", errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Box ref={row} sx={{ py: 2, px: 3 }}>
      <Stack direction="row" sx={{ alignItems: "center", gap: 2, flexWrap: "wrap" }}>
        <Tooltip title={`Change device type: ${deviceLabel}`}>
          <IconButton
            id={`${deviceMenuId}-button`}
            aria-label={`Change device type: ${deviceLabel}`}
            aria-haspopup="menu"
            aria-expanded={deviceMenu !== null}
            aria-controls={deviceMenu ? deviceMenuId : undefined}
            aria-disabled={savingSettings}
            onClick={(event) => {
              if (!savingSettings) setDeviceMenu(event.currentTarget);
            }}
          >
            <DeviceIcon />
          </IconButton>
        </Tooltip>
        <Menu
          anchorEl={deviceMenu}
          anchorOrigin={{ vertical: "bottom", horizontal: "left" }}
          open={deviceMenu !== null}
          onClose={() => setDeviceMenu(null)}
          slotProps={{ list: { id: deviceMenuId, "aria-labelledby": `${deviceMenuId}-button` } }}
        >
          {Object.entries(devices).map(([value, { Icon, label: option }]) => (
            <MenuItem
              key={value}
              role="menuitemradio"
              aria-checked={device === value}
              selected={device === value}
              onClick={() => {
                setDeviceMenu(null);
                if (device !== value) {
                  void changeSettings({ stream_profile: { ...profile, device: value === "generic" ? null : value as ClientDevice } });
                }
              }}
            >
              <ListItemIcon><Icon fontSize="small" /></ListItemIcon>
              {option}
            </MenuItem>
          ))}
        </Menu>
        <Box sx={{ flex: "1 1 260px", minWidth: 0 }}>
          {editing ? (
            <Stack direction="row" sx={{ gap: 1, alignItems: "center", maxWidth: 420 }}>
              <TextField
                value={label}
                autoFocus
                placeholder="Name"
                onChange={(event) => setLabel(event.target.value.slice(0, 64))}
                onKeyDown={(event) => {
                  if (event.key === "Enter") void rename();
                  if (event.key === "Escape") setEditing(false);
                }}
                slotProps={{
                  input: {
                    endAdornment: (
                      <InputAdornment position="end">
                        <IconButton size="small" aria-label="Save name" onClick={() => void rename()}>
                          <Check fontSize="small" />
                        </IconButton>
                      </InputAdornment>
                    ),
                  },
                }}
              />
            </Stack>
          ) : (
            <Stack direction="row" sx={{ alignItems: "center", gap: 0.5 }}>
              <Typography variant="subtitle1" sx={{ fontWeight: 500 }}>
                {client.label ?? "Unnamed client"}
              </Typography>
              <Tooltip title="Rename">
                <IconButton size="small" aria-label="Rename client" onClick={() => setEditing(true)}>
                  <EditOutlined fontSize="small" />
                </IconButton>
              </Tooltip>
            </Stack>
          )}
          {profile.family !== "auto" && (
            <Typography variant="body2" color="text.secondary">Family: {family}</Typography>
          )}
          {profile.compatibility !== "auto" && (
            <Typography variant="body2" color="text.secondary">Compatibility: {compatibilityLabels[profile.compatibility]}</Typography>
          )}
          <Tooltip title={client.fingerprint}>
            <Typography variant="body2" color="text.secondary" sx={{ fontFamily: "monospace" }}>
              {fingerprint(client.fingerprint)}
            </Typography>
          </Tooltip>
          <Typography variant="caption" color="text.secondary">
            {client.paired_at_ms ? `Paired ${relative(client.paired_at_ms, now)} · ` : ""}
            {client.last_seen_ms
              ? `Last seen ${relative(client.last_seen_ms, now)} from ${client.last_address}`
              : "Not seen since Pyroshine started"}
          </Typography>
          {authorized && (
            <Typography component="div" variant="caption" color="text.secondary">
              Active profile: {authorized.family ? familyLabels[authorized.family] : "Unknown"} ({sourceLabels[authorized.family_source]})
              {` · ${compatibilityLabels[authorized.compatibility]}`}
              {authorized.luminance && ` · ${luminanceSources[authorized.luminance.source]}: ${describeLuminance(authorized.luminance.limits)}`}
            </Typography>
          )}
          <ClientProfiles client={client} snapshot={daemon.profiles} />
        </Box>
        <Stack direction="row" sx={{ gap: 1, ml: "auto", flexWrap: "wrap", justifyContent: "flex-end", "& button": { whiteSpace: "nowrap" } }}>
          <Button
            color="inherit"
            variant="text"
            startIcon={<TuneOutlined />}
            aria-expanded={expanded === "settings"}
            onClick={() => toggle("settings")}
          >
            {changed > 0 ? `Settings (${changed})` : "Settings"}
          </Button>
          <Button
            color="inherit"
            variant="text"
            startIcon={<LockOutlined />}
            aria-expanded={expanded === "permissions"}
            onClick={() => toggle("permissions")}
          >
            {limited > 0 ? `Permissions (${limited} off)` : "Permissions"}
          </Button>
          <Button color="error" variant="text" startIcon={<DeleteOutline />} onClick={() => setConfirm(true)}>
            Revoke
          </Button>
        </Stack>
      </Stack>
      <Collapse in={expanded === "settings"} unmountOnExit>
        <ClientSettingsPanel client={{ ...client, settings }} busy={savingSettings} change={changeSettings} />
      </Collapse>
      <Collapse in={expanded === "permissions"} unmountOnExit>
        <PermissionsPanel client={client} />
      </Collapse>
      <ConfirmDialog
        open={confirm}
        title="Revoke this client?"
        confirm={busy ? "Revoking…" : "Revoke"}
        destructive
        busy={busy}
        onConfirm={() => void revoke()}
        onClose={() => setConfirm(false)}
      >
        {client.label ?? "This client"} will need to pair again before it can connect.
        {streaming && " If it owns the running session, that ends too."}
        <RevokedProfiles client={client} profiles={profiles} />
      </ConfirmDialog>
    </Box>
  );
}

/// `text` as a QR code, dark on light in every theme so that cameras read it.
export function QrCode({ text }: { text: string }) {
  const { data, size } = encode(text, { border: 4 });
  const path = data.flatMap((row, y) => row.map((dark, x) => (dark ? `M${x} ${y}h1v1h-1z` : ""))).join("");
  return (
    <svg viewBox={`0 0 ${size} ${size}`} width={240} height={240} role="img" aria-label="Pairing code" shapeRendering="crispEdges">
      <rect width={size} height={size} rx={2} fill="#fff" />
      <path d={path} fill="#000" />
    </svg>
  );
}

/// Pairs Nightjar without a PIN: a code to scan, or the same link to open.
function PairingLinkCard({ clients }: { clients: PairedClient[] }) {
  const daemon = useDaemon();
  const [shown, setShown] = useState<{ link: PairingLink; until: number; before: Set<string> } | null>(null);
  const [busy, setBusy] = useState(false);
  const [copied, setCopied] = useState(false);
  const [device, setDevice] = useState<ClientDevice | null>(null);
  const now = useNow();
  const remaining = shown ? shown.until - now : 0;
  const joined = shown && clients.find((client) => !shown.before.has(client.fingerprint));

  useEffect(() => {
    if (!joined) return;
    daemon.notify("success", `${joined.label ?? "The new client"} is paired.`);
    setShown(null);
  }, [joined?.fingerprint]);

  const create = async () => {
    setBusy(true);
    setCopied(false);
    try {
      const link = await api.createPairingLink(device);
      setShown({ link, until: Date.now() + link.expires_in_ms, before: new Set(clients.map((client) => client.fingerprint)) });
    } catch (e) {
      daemon.notify("error", errorMessage(e));
    } finally {
      setBusy(false);
    }
  };
  const withdraw = async () => {
    setShown(null);
    try {
      await api.withdrawPairingLink();
    } catch (e) {
      daemon.notify("error", errorMessage(e));
    }
  };
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(shown?.link.link ?? "");
      setCopied(true);
    } catch {
      daemon.notify("warning", "The browser did not allow copying. Select the link and copy it.");
    }
  };

  return (
    <Card>
      <CardContent sx={{ p: 3 }}>
        {shown && remaining > 0 ? (
          <Stack direction={{ xs: "column", sm: "row" }} sx={{ gap: 3, alignItems: { sm: "center" } }}>
            <QrCode text={shown.link.link} />
            <Stack sx={{ gap: 1.5, flex: 1, minWidth: 0 }}>
              <Typography variant="h6">Scan this code in Nightjar</Typography>
              <Typography variant="body2" color="text.secondary">
                On a phone or tablet: Add PC, then Scan QR code. On a computer, paste the link in Add PC. The device must
                reach this PC at {shown.link.address}.
              </Typography>
              <TextField
                size="small"
                label="Pairing link"
                value={shown.link.link}
                onFocus={(event) => event.target.select()}
                slotProps={{ input: { readOnly: true } }}
              />
              <Stack direction="row" sx={{ gap: 1, flexWrap: "wrap" }}>
                <Button variant="contained" onClick={() => void copy()}>
                  {copied ? "Copied" : "Copy link"}
                </Button>
                <Button color="inherit" onClick={() => void withdraw()}>
                  Cancel
                </Button>
              </Stack>
              <Typography variant="caption" color="text.secondary">
                Works once, for another {Math.floor(remaining / 60000)}:
                {String(Math.floor((remaining % 60000) / 1000)).padStart(2, "0")}. Whoever has it can pair.
              </Typography>
            </Stack>
          </Stack>
        ) : (
          <Stack direction={{ xs: "column", sm: "row" }} sx={{ gap: 2, alignItems: { sm: "center" } }}>
            <Box sx={{ flex: 1 }}>
              <Typography sx={{ mb: 0.5 }}>{shown ? "The pairing code expired." : "Pair without a PIN"}</Typography>
              <Typography variant="body2" color="text.secondary">
                Show a code that Nightjar scans, or a link to open on the device. Moonlight needs the PIN.
              </Typography>
              <Box sx={{ mt: 1.5 }}>
                <DevicePicker device={device} disabled={busy} onChange={setDevice} />
              </Box>
            </Box>
            <Button variant="outlined" startIcon={<QrCode2 />} disabled={busy} onClick={() => void create()}>
              Show code
            </Button>
          </Stack>
        )}
      </CardContent>
    </Card>
  );
}

/// `opened` is the fingerprint of the client whose settings a link opens.
export function ClientsPage({ request, opened = null }: { request: string | null; opened?: string | null }) {
  const daemon = useDaemon();
  const requests = daemon.pairing?.requests ?? [];
  const deadlines = useDeadlines(requests);
  const clients = daemon.clients?.clients ?? [];
  // Warn only about links to requests this page never saw (expired before it
  // opened); a request that completes while shown is reported by its outcome.
  const seen = useRef(new Set<string>());
  requests.forEach((pending) => seen.current.add(pending.request));
  const missing = request && !seen.current.has(request);
  const [missingDismissed, setMissingDismissed] = useState(false);
  useEffect(() => setMissingDismissed(false), [request]);

  return (
    <>
      <PageHeader title="Clients" subtitle="Approve new devices and manage the ones that can stream from this PC." />

      <Typography variant="h6" sx={{ mb: 1.5 }}>
        Pairing requests
      </Typography>
      {daemon.pairing && !daemon.pairing.enabled && (
        <Alert severity="info" sx={{ mb: 2 }}>
          Pairing is turned off. Turn it on in Settings → Pairing &amp; encryption → Allow new pairings.
        </Alert>
      )}
      {missing && !missingDismissed && (
        <Alert severity="warning" sx={{ mb: 2 }} onClose={() => setMissingDismissed(true)}>
          That pairing request is gone. It expired, finished, or the device sent a new one.
        </Alert>
      )}
      <Stack sx={{ gap: 2, mb: 4 }}>
        {requests.length === 0 ? (
          <Card>
            <CardContent sx={{ p: 3 }}>
              <Typography sx={{ mb: 1 }}>No client is waiting to pair.</Typography>
              <Typography variant="body2" color="text.secondary">
                Select this PC in Nightjar or Moonlight. The client shows a PIN and the request appears here.
              </Typography>
            </CardContent>
          </Card>
        ) : (
          requests.map((pending) => (
            <PendingCard
              key={pending.request}
              request={pending}
              deadline={deadlines.get(pending.request) ?? Date.now()}
              focused={pending.request === request || requests.length === 1}
            />
          ))
        )}
        {daemon.pairing?.enabled && daemon.clients && <PairingLinkCard clients={clients} />}
      </Stack>

      <Stack direction="row" sx={{ alignItems: "baseline", gap: 1, mb: 1.5 }}>
        <Typography variant="h6">Paired clients</Typography>
        <Chip size="small" label={clients.length} />
      </Stack>
      <Card sx={{ mb: 3 }}>
        {clients.length === 0 ? (
          <CardContent sx={{ p: 3 }}>
            <Typography color="text.secondary">No paired clients.</Typography>
          </CardContent>
        ) : (
          clients.map((client, index) => (
            <Box key={client.fingerprint}>
              {index > 0 && <Divider />}
              <ClientRow client={client} opened={client.fingerprint === opened} />
            </Box>
          ))
        )}
      </Card>
      {daemon.clients && daemon.clients.legacy_client_ids.length > 0 && (
        <Alert severity="info" sx={{ mb: 3 }}>
          {daemon.clients.legacy_client_ids.length} older client IDs have no certificate on file. They can't connect on
          their own.
        </Alert>
      )}
      <Typography variant="body2" color="text.secondary">
        You can also pair from a terminal: run <Box component="code">pyroshine pair</Box> on the host (no sudo), then
        start pairing on the client and enter its PIN.
      </Typography>
    </>
  );
}
