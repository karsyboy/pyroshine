import DialogTitle from "@mui/material/DialogTitle";
import DialogContent from "@mui/material/DialogContent";
import DialogActions from "@mui/material/DialogActions";
import Dialog from "@mui/material/Dialog";
import { useEffect, useRef, useState } from "react";
import Alert from "@mui/material/Alert";
import Autocomplete from "@mui/material/Autocomplete";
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
import LinearProgress from "@mui/material/LinearProgress";
import MenuItem from "@mui/material/MenuItem";
import Stack from "@mui/material/Stack";
import Switch from "@mui/material/Switch";
import TextField from "@mui/material/TextField";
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
import QrCode2 from "@mui/icons-material/QrCode2";
import PhonelinkLock from "@mui/icons-material/PhonelinkLock";
import { encode } from "uqr";
import { api, errorKind, errorMessage } from "../api/client";
import type { ClientPermissions, ClientProfile, ClientSettings, DisplayLuminance, EffectiveClientProfile, PairedClient, PairingLink, PendingPairing } from "../api/types";
import { ConfirmDialog, PageHeader } from "../components/common";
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
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const remaining = Math.max(0, deadline - now);
  const expired = remaining === 0 && !request.approved;
  const pinValid = /^\d{4,16}$/.test(pin);

  const approve = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.approvePairing(request.client_id, request.request, pin, label);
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

const SWITCHED_SETTINGS: { key: SwitchedSetting; label: string; help: string }[] = [
  { key: "adaptive_bitrate", label: "Adapt the bitrate to the network", help: "For Nightjar. Lowers the bitrate while the connection cannot keep up." },
  { key: "night_mode", label: "Night mode", help: "Brings quiet sounds up and loud ones down." },
  { key: "headphone_surround", label: "Headphone surround", help: "For stereo streams: places a game's 7.1 sound around the listener." },
];

/// A number that is saved when the field is left or Enter is pressed. Empty is `null`.
function NumberSetting({
  label,
  help,
  unit,
  value,
  bounds,
  optional,
  disabled,
  onSave,
}: {
  label: string;
  help: string;
  unit: string;
  value: number | null;
  bounds: [number, number];
  optional?: boolean;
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
    if (!invalid && parsed !== value) onSave(parsed);
  };
  return (
    <TextField
      type="number"
      label={label}
      value={text}
      disabled={disabled}
      error={invalid}
      placeholder={optional ? "No limit" : undefined}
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

/// The names that `validate_name` in `sandbox/profiles.rs` takes.
const PROFILE_NAME = /^[A-Za-z0-9_-][A-Za-z0-9_.-]{0,63}$/;

/// What the profile `name` means beside the ones that `others` use.
export function profileHelp(name: string, others: PairedClient[]): string {
  if (name === "") {
    return "Empty: this PC's Steam. With a name, such as anna, games this device starts use a separate Steam with its own sign-in and downloads.";
  }
  if (!PROFILE_NAME.test(name)) {
    return "Use only unaccented letters, digits, dashes, underscores and dots, without spaces or a dot at the start.";
  }
  const label = (client: PairedClient) => client.label ?? "another device";
  const same = others.filter((client) => client.settings.steam_profile === name);
  if (same.length > 0) return `The same Steam as on ${same.map(label).join(", ")}.`;
  const similar = others.find((client) => client.settings.steam_profile?.toLowerCase() === name.toLowerCase());
  if (similar) return `Not the same Steam as “${similar.settings.steam_profile}” on ${label(similar)}: capital letters count.`;
  return "A separate Steam with its own sign-in and downloads. Applies to the next game this device starts.";
}

/// The profile's name, saved when the field is left, Enter is pressed or a name of another
/// device is picked. Empty is `null`.
function ProfileSetting({
  value,
  others,
  busy,
  onSave,
}: {
  value: string | null;
  others: PairedClient[];
  /** While a change is saved. The field keeps the focus, for whoever uses the keyboard. */
  busy: boolean;
  onSave: (value: string | null) => void;
}) {
  const [text, setText] = useState(value ?? "");
  const [saved, setSaved] = useState(value);
  if (value !== saved) {
    setSaved(value);
    setText(value ?? "");
  }
  const save = (entered: string) => {
    const name = entered.trim();
    if ((name === "" || PROFILE_NAME.test(name)) && name !== (value ?? "")) onSave(name || null);
  };
  const name = text.trim();
  return (
    <Autocomplete
      freeSolo
      options={[...new Set(others.flatMap((client) => client.settings.steam_profile ?? []))].sort()}
      value={value}
      inputValue={text}
      readOnly={busy}
      onInputChange={(_, input) => setText(input)}
      onChange={(_, picked) => save(picked ?? "")}
      onBlur={() => save(text)}
      renderInput={(params) => (
        <TextField
          {...params}
          label="Steam profile"
          placeholder="This PC's Steam"
          error={name !== "" && !PROFILE_NAME.test(name)}
          helperText={profileHelp(name, others)}
          slotProps={{
            ...params.slotProps,
            inputLabel: { ...params.slotProps.inputLabel, shrink: true },
            htmlInput: { ...params.slotProps.htmlInput, maxLength: 64, spellCheck: false, autoCapitalize: "none" },
          }}
        />
      )}
    />
  );
}

const familyLabels = {
  auto: "Auto",
  mac_enhanced: "macOS Enhanced",
  qt_v_plus: "Qt V+",
  moonlight_apple: "Moonlight Apple",
  void_link: "VoidLink",
} satisfies Record<ClientProfile["family"], string>;

const compatibilityLabels = {
  auto: "Auto",
  standard: "Standard",
  foundation: "Foundation",
} satisfies Record<ClientProfile["compatibility"], string>;

const sourceLabels = {
  manual: "manual",
  detected: "detected at authorization",
  unknown: "no family hint",
  conflicting: "conflicting family hints",
} satisfies Record<EffectiveClientProfile["family_source"], string>;

const autoHdrFields = [
  ["peak_nits", "Peak (nit)", 100, 10000],
  ["sdr_white_nits", "SDR white (nit)", 80, 500],
  ["middle_gray_nits", "Middle gray (nit)", 1, 200],
  ["intensity_percent", "Intensity (%)", 0, 100],
  ["contrast_percent", "Contrast (%)", 50, 200],
  ["saturation_percent", "Saturation (%)", 0, 200],
] as const;

const luminanceFields = [
  ["min_nits", "Minimum (nit)"],
  ["max_nits", "Peak (nit)"],
  ["max_average_nits", "Maximum average (nit)"],
] as const;

const luminanceSources = { manual: "Manual", client: "Client", host: "Host reference" };

function describeLuminance(limits: DisplayLuminance) {
  return `${limits.min_nits}–${limits.max_nits} nit · ${limits.max_average_nits} nit max average`;
}

function ClientProfileEditor({ client, close }: { client: PairedClient; close: () => void }) {
  const [profile, setProfile] = useState<ClientProfile>(client.settings.profile ?? { family: "auto", compatibility: "auto" });
  const [manual, setManual] = useState(!!profile.luminance);
  const [limits, setLimits] = useState(() => ({
    min_nits: profile.luminance?.min_nits.toString() ?? "",
    max_nits: profile.luminance?.max_nits.toString() ?? "",
    max_average_nits: profile.luminance?.max_average_nits.toString() ?? "",
  }));
  const incomplete = manual && luminanceFields.some(([key]) => limits[key] === "");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const save = async () => {
    setSaving(true);
    setError(null);
    try {
      await api.setClientSettings(client.fingerprint, { ...client.settings, profile: {
        ...profile,
        auto_hdr_tuning: profile.auto_hdr_tuning ?? null,
        luminance: manual ? {
          min_nits: Number(limits.min_nits),
          max_nits: Number(limits.max_nits),
          max_average_nits: Number(limits.max_average_nits),
        } : null,
      } });
      close();
    } catch (e) {
      setError(errorMessage(e));
      setSaving(false);
    }
  };

  return (
    <Dialog open onClose={saving ? undefined : close} aria-labelledby="client-profile-title" fullWidth maxWidth="xs">
      <DialogTitle id="client-profile-title">Game Mode profile</DialogTitle>
      <DialogContent>
        <Stack sx={{ gap: 2, pt: 1 }}>
          <Typography variant="body2" color="text.secondary">
            {client.label ?? "Unnamed client"} · {fingerprint(client.fingerprint)}
          </Typography>
          <TextField
            select
            label="Family"
            value={profile.family}
            disabled={saving}
            onChange={(event) => setProfile({ ...profile, family: event.target.value as ClientProfile["family"] })}
          >
            {Object.entries(familyLabels).map(([value, label]) => <MenuItem key={value} value={value}>{label}</MenuItem>)}
          </TextField>
          <TextField
            select
            label="Compatibility"
            value={profile.compatibility}
            disabled={saving}
            onChange={(event) =>
              setProfile({ ...profile, compatibility: event.target.value as ClientProfile["compatibility"] })
            }
          >
            {Object.entries(compatibilityLabels).map(([value, label]) => <MenuItem key={value} value={value}>{label}</MenuItem>)}
          </TextField>
          <TextField
            select
            label="HDR display luminance"
            value={manual ? "manual" : "auto"}
            disabled={saving}
            onChange={(event) => setManual(event.target.value === "manual")}
            helperText="Applies to Game Mode PQ on next launch or resume."
          >
            <MenuItem value="auto">Automatic</MenuItem>
            <MenuItem value="manual">Manual</MenuItem>
          </TextField>
          <TextField
            select
            label="Auto HDR permission"
            value={profile.auto_hdr_veto ? "block" : "allow"}
            disabled={saving}
            onChange={(event) => setProfile({ ...profile, auto_hdr_veto: event.target.value === "block" })}
            helperText="Applies at next launch or resume."
          >
            <MenuItem value="allow">Follow application setting</MenuItem>
            <MenuItem value="block">Block SDR expansion</MenuItem>
          </TextField>
          {!profile.auto_hdr_veto && autoHdrFields.map(([key, label, min, max]) => (
            <TextField
              key={key}
              label={`Auto HDR ${label}`}
              type="number"
              value={profile.auto_hdr_tuning?.[key] ?? ""}
              placeholder="Inherit"
              disabled={saving}
              onChange={(event) => {
                const tuning = { ...profile.auto_hdr_tuning };
                if (event.target.value === "") delete tuning[key];
                else tuning[key] = Number(event.target.value);
                setProfile({ ...profile, auto_hdr_tuning: Object.keys(tuning).length ? tuning : null });
              }}
              slotProps={{ htmlInput: { min, max, step: 1 } }}
              helperText="Leave blank to inherit the application or global value."
            />
          ))}
          {manual && luminanceFields.map(([key, label]) => (
            <TextField
              key={key}
              label={label}
              type="number"
              required
              value={limits[key]}
              disabled={saving}
              onChange={(event) => setLimits({ ...limits, [key]: event.target.value })}
              slotProps={{ htmlInput: { step: "any" } }}
            />
          ))}
          {error && <Alert severity="error">{error}</Alert>}
        </Stack>
      </DialogContent>
      <DialogActions>
        <Button onClick={close} disabled={saving}>Cancel</Button>
        <Button variant="contained" disabled={saving || incomplete} onClick={() => void save()}>Save profile</Button>
      </DialogActions>
    </Dialog>
  );
}

/// How one client's streams differ from the settings. Each change saves at once.
export function ClientSettingsPanel({ client }: { client: PairedClient }) {
  const daemon = useDaemon();
  const [editingProfile, setEditingProfile] = useState(false);
  const authorized = client.authorized_profile;
  const [busy, setBusy] = useState(false);
  const { settings } = client;
  const limit = settings.frame_limit;

  const change = async (changes: Partial<ClientSettings>) => {
    setBusy(true);
    try {
      await api.setClientSettings(client.fingerprint, { ...settings, ...changes });
    } catch (e) {
      daemon.notify("error", errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Box sx={{ pt: 2, pl: { md: 5 } }}>
      <Typography variant="body2" color="text.secondary" sx={{ mb: 2.5 }}>
        These apply from the next connection. What the device itself chooses comes first, except above the highest bitrate.
      </Typography>
      <Box sx={{ display: "grid", gridTemplateColumns: { xs: "1fr", md: "1fr 1fr" }, columnGap: 3, rowGap: 2.5 }}>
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
        {SWITCHED_SETTINGS.map(({ key, label, help }) => (
          <TextField
            key={key}
            select
            label={label}
            helperText={help}
            disabled={busy}
            value={settings[key] === null ? "default" : settings[key] ? "on" : "off"}
            onChange={(event) => void change({ [key]: event.target.value === "default" ? null : event.target.value === "on" })}
          >
            <MenuItem value="default">PC default</MenuItem>
            <MenuItem value="on">On</MenuItem>
            <MenuItem value="off">Off</MenuItem>
          </TextField>
        ))}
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
        {limit !== null && typeof limit === "object" && (
          <NumberSetting
            label="Frames per second"
            help="The most that the game draws."
            unit="FPS"
            value={limit.fps}
            bounds={[10, 1000]}
            disabled={busy}
            onSave={(fps) => fps !== null && void change({ frame_limit: { fps: Math.round(fps) } })}
          />
        )}
        <ProfileSetting
          value={settings.steam_profile}
          others={(daemon.clients?.clients ?? []).filter((other) => other.fingerprint !== client.fingerprint)}
          busy={busy}
          onSave={(steam_profile) => void change({ steam_profile })}
        />
      </Box>
      <Stack direction="row" spacing={2} sx={{ mt: 2, alignItems: "center", flexWrap: "wrap" }}>
        <Button size="small" disabled={busy} onClick={() => setEditingProfile(true)}>HDR and compatibility</Button>
        {authorized && (
          <Typography variant="caption" color="text.secondary">
            Active profile: {authorized.family ? familyLabels[authorized.family] : "Unknown"} ({sourceLabels[authorized.family_source]})
            {authorized.luminance && ` · ${luminanceSources[authorized.luminance.source]}: ${describeLuminance(authorized.luminance.limits)}`}
          </Typography>
        )}
      </Stack>
      {editingProfile && <ClientProfileEditor client={client} close={() => setEditingProfile(false)} />}
    </Box>
  );
}

function ClientRow({ client }: { client: PairedClient }) {
  const daemon = useDaemon();
  const now = useNow(15000);
  const [editing, setEditing] = useState(false);
  const [label, setLabel] = useState(client.label ?? "");
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const [expanded, setExpanded] = useState<"permissions" | "settings" | null>(null);
  const toggle = (panel: "permissions" | "settings") => setExpanded(expanded === panel ? null : panel);
  const changed = Object.values(client.settings).filter((value) => value != null).length;
  const limited = PERMISSIONS.filter(({ key, extra }) => !extra && !client.permissions[key]).length;
  const streaming = daemon.session?.phase !== "idle" && daemon.session?.phase !== undefined;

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
    <Box sx={{ py: 2, px: 3 }}>
      <Stack direction="row" sx={{ alignItems: "center", gap: 2, flexWrap: "wrap" }}>
        <Devices color="action" />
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
        </Box>
        <Stack direction="row" sx={{ gap: 1, ml: "auto", flexWrap: "wrap", justifyContent: "flex-end", "& button": { whiteSpace: "nowrap" } }}>
          <Button
            color="inherit"
            variant="text"
            startIcon={<TuneOutlined />}
            aria-expanded={expanded === "settings"}
            onClick={() => toggle("settings")}
          >
            {changed > 0 ? `Stream settings (${changed})` : "Stream settings"}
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
        <ClientSettingsPanel client={client} />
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
        {client.settings.steam_profile && ` The Steam profile “${client.settings.steam_profile}” with its games stays on this PC.`}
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
      const link = await api.createPairingLink();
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

export function ClientsPage({ request }: { request: string | null }) {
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
              <ClientRow client={client} />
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
