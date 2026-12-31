import { Fragment, useEffect, useState, type ReactNode } from "react";
import Alert from "@mui/material/Alert";
import AlertTitle from "@mui/material/AlertTitle";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Card from "@mui/material/Card";
import CardContent from "@mui/material/CardContent";
import Checkbox from "@mui/material/Checkbox";
import Chip from "@mui/material/Chip";
import FormControlLabel from "@mui/material/FormControlLabel";
import LinearProgress from "@mui/material/LinearProgress";
import Stack from "@mui/material/Stack";
import TextField from "@mui/material/TextField";
import Typography from "@mui/material/Typography";
import Add from "@mui/icons-material/Add";
import CleaningServicesOutlined from "@mui/icons-material/CleaningServicesOutlined";
import ContentCopy from "@mui/icons-material/ContentCopy";
import DevicesOutlined from "@mui/icons-material/DevicesOutlined";
import DeleteOutline from "@mui/icons-material/DeleteOutlineOutlined";
import EditOutlined from "@mui/icons-material/EditOutlined";
import LockOutlined from "@mui/icons-material/LockOutlined";
import RestartAlt from "@mui/icons-material/RestartAlt";
import { api, errorMessage } from "../api/client";
import { HOST_PROFILE, type Profile, type ProfileClient, type ProfileCopy, type MainProfile, type PairedClient, type PlayTimesSnapshot } from "../api/types";
import { ConfirmDialog, Facts, Hint, PageHeader } from "../components/common";
import { ProfileBadge } from "../components/ProfileParts";
import { DevicesDialog } from "../components/ProfileDevices";
import { ProfileDialog } from "../components/ProfileDialog";
import { DesktopDevicesCard } from "../components/DesktopDevices";
import { MainIconDialog } from "../components/IconPicker";
import { PinDialog } from "../components/ProfilePin";
import { assignments, backToMain, comesWithMain, profileLabel, copyName, deviceName, freeColor, hasNothing, list, MAIN_PROFILE, MAX_NAME, nameProblem, playedTexts, playTime, sizeText } from "../state/profiles";
import { useDaemon } from "../state/daemon";
import { bytes } from "../util/format";

const EXPLANATION =
  "A profile is a separate Steam on this PC for one person, with its own sign-in and saves. It can play the games that are installed on this PC, without storing them again.";

function sharedText(profile: Profile): string {
  const games = profile.shared_games;
  if (games === "all") return "All of this PC's installed games";
  if (games === "none") return "None. It installs its own games";
  return games.length === 1 ? "1 chosen game" : `${games.length} chosen games`;
}

/// Whether the copy still runs.
function isRunning(copy: ProfileCopy | null | undefined): copy is ProfileCopy {
  return copy?.state === "copying" || copy?.state === "waiting";
}

/// What the session or the settings keep the operator from doing, or null.
function obstacle(profile: Profile): string | null {
  if (profile.in_session) return "It is being played now. End the session on Home to copy, reset or delete it.";
  if (profile.applications.length > 0) {
    const several = profile.applications.length > 1;
    return `The settings always run ${list(profile.applications)} in it. To delete it, first change ${several ? "those entries" : "that entry"} under Applications and restart Pyroshine.`;
  }
  return null;
}

/// The devices of a profile. `clients` are all paired ones, to tell apart those with the same name.
function Devices({ devices, clients, navigate }: { devices: ProfileClient[]; clients: PairedClient[]; navigate: (to: string) => void }) {
  if (devices.length === 0) return <span>None yet</span>;
  return (
    <Stack direction="row" sx={{ gap: 0.75, flexWrap: "wrap" }}>
      {devices.map((client) => (
        <Chip
          key={client.fingerprint}
          size="small"
          label={deviceName(client, clients)}
          variant={client.by_default ? "outlined" : "filled"}
          onClick={() => navigate(`clients?client=${client.fingerprint}`)}
        />
      ))}
    </Stack>
  );
}

/// Says that the profile asks for a PIN.
function PinChip({ on }: { on: boolean | undefined }) {
  return on ? <Chip size="small" variant="outlined" icon={<LockOutlined />} label="PIN" /> : null;
}

function PinButton({ on, onClick }: { on: boolean | undefined; onClick: () => void }) {
  return (
    <Button size="small" startIcon={<LockOutlined />} onClick={onClick}>
      {on ? "Change PIN" : "Set PIN"}
    </Button>
  );
}

function DevicesButton({ onClick }: { onClick: () => void }) {
  return (
    <Button size="small" variant="outlined" startIcon={<DevicesOutlined />} onClick={onClick}>
      Choose devices
    </Button>
  );
}

/// This PC's own account among the profiles.
export function MainProfileCard({
  main,
  clients,
  navigate,
  onDevices,
  onIcon,
  onPin,
}: {
  main: MainProfile;
  clients: PairedClient[];
  navigate: (to: string) => void;
  onDevices: () => void;
  onIcon: () => void;
  /// Absent while there is no other profile: its PIN would lock nothing.
  onPin?: () => void;
}) {
  const byDefault = main.clients.filter((client) => client.by_default);
  const assigned = main.clients.filter((client) => !client.by_default);
  const rows: [string, ReactNode][] = [];
  if (assigned.length > 0 || byDefault.length === 0) rows.push(["Devices", <Devices key="devices" devices={assigned} clients={clients} navigate={navigate} />]);
  if (byDefault.length > 0) {
    rows.push([
      "By default",
      <Stack key="default" sx={{ gap: 0.75 }}>
        <Devices devices={byDefault} clients={clients} navigate={navigate} />
        <Typography variant="body2" color="text.secondary">
          You gave {byDefault.length === 1 ? "it" : "them"} no profile, so {byDefault.length === 1 ? "it has" : "they have"} this one.
        </Typography>
      </Stack>,
    ]);
  }
  return (
    <Card component="section" aria-label={MAIN_PROFILE}>
      <CardContent sx={{ display: "flex", flexDirection: "column", gap: 2, height: "100%", boxSizing: "border-box" }}>
        <Stack direction="row" sx={{ alignItems: "center", gap: 1.5 }}>
          <ProfileBadge profile={{ name: MAIN_PROFILE, color: null, icon: main.icon }} />
          <Typography variant="h6" component="h2" sx={{ flex: 1, minWidth: 0 }}>
            {MAIN_PROFILE}
          </Typography>
          <PinChip on={onPin && main.has_pin} />
          <OnChip on={main.in_session} />
        </Stack>
        <Typography variant="body2">This PC's own Steam, with your sign-in and saves, all other applications of this PC and Desktop Mode.</Typography>
        <Facts dense rows={rows} />
        <Stack direction="row" sx={{ mt: "auto", gap: 1, flexWrap: "wrap" }}>
          <DevicesButton onClick={onDevices} />
          <Button size="small" startIcon={<EditOutlined />} onClick={onIcon}>
            Change icon
          </Button>
          {onPin && <PinButton on={main.has_pin} onClick={onPin} />}
        </Stack>
      </CardContent>
    </Card>
  );
}

function OnChip({ on }: { on: boolean }) {
  return <Chip size="small" color={on ? "success" : "default"} label={on ? "On" : "Off"} />;
}

/// A device that has no profile at all: it can only come from settings of an earlier version, or damaged ones.
export function NothingAlert({ client, clients, onMain }: { client: PairedClient; clients: PairedClient[]; onMain: () => void }) {
  return (
    <Alert severity="warning" sx={{ mb: 3, overflowWrap: "anywhere" }}>
      <AlertTitle>{deviceName(client, clients)} is offered nothing</AlertTitle>
      It has no profile, not even the Main profile. Choose it on the card of a profile, or give it the Main profile, with {comesWithMain([client])}.
      <Box sx={{ mt: 1.5 }}>
        <Button size="small" color="inherit" variant="outlined" onClick={onMain}>
          Give it the Main profile
        </Button>
      </Box>
    </Alert>
  );
}

/// How far a copy is, with a way to stop it.
export function CopyProgress({ copy, onStop }: { copy: ProfileCopy; onStop: () => void }) {
  const { done_bytes: done, total_bytes: total } = copy;
  const known = total > 0;
  return (
    <Stack sx={{ gap: 1, alignItems: "flex-start" }}>
      <LinearProgress
        sx={{ alignSelf: "stretch" }}
        aria-label={`Copying to ${copy.name}`}
        variant={known ? "determinate" : "indeterminate"}
        value={known ? Math.floor((100 * done) / total) : undefined}
      />
      <Typography variant="body2" sx={{ overflowWrap: "anywhere" }}>
        Copying to “{copy.name}”{known && `: ${bytes(done)} of ${bytes(total)}`}
      </Typography>
      <Typography variant="body2" color="text.secondary">
        {copy.state === "waiting"
          ? "It goes on when nothing streams."
          : "Starting this profile stops the copy. Until it is done, it cannot be reset or deleted."}
      </Typography>
      <Button size="small" variant="outlined" onClick={onStop}>
        Stop copying
      </Button>
    </Stack>
  );
}

/// A list with a line for each entry.
function Lines({ children }: { children: ReactNode[] }) {
  return (
    <Stack component="ul" role="list" sx={{ gap: 0.25, m: 0, p: 0, listStyle: "none" }}>
      {children.map((line, index) => (
        <li key={index}>{line}</li>
      ))}
    </Stack>
  );
}

/// How long a profile was played and what, as rows of its card; none while there is nothing to tell.
function played(profile: Profile, times: PlayTimesSnapshot | null): [string, ReactNode][] {
  const time = times?.profiles.find(({ id }) => id === profile.id);
  if (!times || !time) return [];
  const rows: [string, ReactNode][] = [["Played", <Lines key="played">{playedTexts(time, times)}</Lines>]];
  if (time.games.length > 0) {
    rows.push([
      "Most played",
      <Lines key="games">
        {time.games.map(({ title, played_ms }, index) => (
          // A title can come from the game's window: its direction must not turn the time around.
          <Fragment key={index}>
            <bdi>{title}</bdi> ({playTime(played_ms)})
          </Fragment>
        ))}
      </Lines>,
    ]);
  }
  return rows;
}

export function ProfileCard({
  profile,
  profiles,
  clients,
  copy,
  playTimes,
  streaming,
  navigate,
  onDevices,
  onEdit,
  onPin,
  onCopy,
  onStopCopy,
  onReset,
  onDelete,
}: {
  profile: Profile;
  profiles: Profile[];
  /// All paired devices.
  clients: PairedClient[];
  /// The copy of any profile that runs, or how the last one ended.
  copy?: ProfileCopy | null;
  /// Null until they arrive.
  playTimes: PlayTimesSnapshot | null;
  /// Something streams, so no sizes are measured.
  streaming: boolean;
  navigate: (to: string) => void;
  onDevices: () => void;
  onEdit: () => void;
  onPin: () => void;
  onCopy: () => void;
  onStopCopy: () => void;
  onReset: () => void;
  onDelete: () => void;
}) {
  const blocked = obstacle(profile);
  const copying = isRunning(copy);
  const copied = copying && copy.source === profile.id;
  const label = profileLabel(profile, profiles);
  const sizes = profile.sizes ? sizeText(profile.sizes) : streaming ? "Measured when nothing streams" : "Measuring…";
  return (
    <Card component="section" aria-label={label}>
      <CardContent sx={{ display: "flex", flexDirection: "column", gap: 2, height: "100%", boxSizing: "border-box" }}>
        <Stack direction="row" sx={{ alignItems: "center", gap: 1.5 }}>
          <ProfileBadge profile={profile} />
          <Typography variant="h6" component="h2" sx={{ flex: 1, minWidth: 0, overflowWrap: "anywhere" }}>
            {label}
          </Typography>
          <PinChip on={profile.has_pin} />
          <OnChip on={profile.in_session} />
        </Stack>
        <Facts
          dense
          rows={[
            ["Devices", <Devices key="devices" devices={profile.clients} clients={clients} navigate={navigate} />],
            ...played(profile, playTimes),
            ["Shared games", sharedText(profile)],
            ["Files", profile.view === "short" ? "Sees only its own" : "Sees this PC's too, except your home folder"],
            ["Space", sizes],
            ...(profile.empties_itself
              ? [["After each use", <Chip key="empties" size="small" variant="outlined" icon={<CleaningServicesOutlined />} label="Empties itself" />] as [string, ReactNode]]
              : []),
          ]}
        />
        {copied && <CopyProgress copy={copy} onStop={onStopCopy} />}
        {blocked && (
          <Typography variant="body2" color="text.secondary">
            {blocked}
          </Typography>
        )}
        <Stack direction="row" sx={{ gap: 1, flexWrap: "wrap", mt: "auto" }}>
          <DevicesButton onClick={onDevices} />
          <Button size="small" startIcon={<EditOutlined />} onClick={onEdit}>
            Change
          </Button>
          <PinButton on={profile.has_pin} onClick={onPin} />
          <Button size="small" startIcon={<ContentCopy />} disabled={profile.in_session || copying} onClick={onCopy}>
            Copy
          </Button>
          <Button size="small" startIcon={<RestartAlt />} disabled={profile.in_session || copied} onClick={onReset}>
            Reset
          </Button>
          <Button size="small" color="error" startIcon={<DeleteOutline />} disabled={blocked !== null || copied} onClick={onDelete}>
            Delete
          </Button>
        </Stack>
      </CardContent>
    </Card>
  );
}

/// ` (1.0 GiB)`, or nothing while the size is unknown or zero.
function size(count: number | undefined): string {
  return count ? ` (${bytes(count)})` : "";
}

/// What a reset deletes and keeps.
export function ResetText({ profile, games, onGames, busy }: { profile: Profile; games: boolean; onGames: (games: boolean) => void; busy?: boolean }) {
  return (
    <Stack sx={{ gap: 1.5 }}>
      <span>
        <b>Deleted:</b> the Steam sign-in, all settings and all saves{size(profile.sizes?.home_bytes)}. Only saves in Steam Cloud come back. This
        cannot be undone.
      </span>
      <span>
        <b>Kept:</b> the profile, its devices, the play times on its card{games ? "" : ", the games it installed"} and this PC's own games. The person signs in to Steam again.
        {games
          ? ""
          : " Games, Proton versions and runtimes that the profile installed or updated itself stay with everything in their folders, a few old games' saves included, and run when the next person starts them. Is the profile for somebody else now? Then delete them, too."}
      </span>
      <FormControlLabel
        control={<Checkbox checked={games} disabled={busy} onChange={(event) => onGames(event.target.checked)} />}
        label={`Also delete the games and updates it downloaded${size(profile.sizes?.games_bytes)}`}
      />
    </Stack>
  );
}

/// What a copy has and the space it takes. `reset` leaves out what a reset deletes.
export function CopyText({
  profile,
  streaming,
  reset,
  onReset,
  busy,
}: {
  profile: Profile;
  streaming: boolean;
  reset: boolean;
  onReset: (reset: boolean) => void;
  busy?: boolean;
}) {
  const { sizes } = profile;
  let space = streaming ? "It is measured when nothing streams." : "Measuring…";
  if (sizes?.copy_bytes === 0) {
    space = "Usually none. Both profiles use the same files on the disk until one of them changes them. The copy stops if the disk runs short of space.";
  } else if (sizes) {
    space = `Up to ${bytes(reset ? Math.min(sizes.games_bytes, sizes.copy_bytes) : sizes.copy_bytes)}.`;
  }
  return (
    <Stack sx={{ gap: 1.5 }}>
      <span>
        {reset
          ? "The copy is a new profile with the same settings and the games that this one installed, with everything in their folders, whoever put it there. For somebody you do not know, make a new profile instead. No device uses it yet."
          : "The copy is a new profile with the same settings, games and saves. No device uses it yet."}
      </span>
      {profile.empties_itself && <span>It empties itself after each use, too.</span>}
      <span>
        <b>Space:</b> {space}
      </span>
      <span>
        <b>Steam:</b>{" "}
        {reset
          ? "The person signs in to Steam in the copy."
          : "The copy is signed in with the same Steam account, and Steam may ask to sign in again."}
      </span>
      <FormControlLabel
        control={<Checkbox checked={reset} disabled={busy} onChange={(event) => onReset(event.target.checked)} />}
        label="Copy without the Steam sign-in, settings and saves"
      />
    </Stack>
  );
}

/// How the last copy ended.
export function CopyResult({ copy, onClose }: { copy: ProfileCopy; onClose: () => void }) {
  if (copy.state === "failed") {
    return (
      <Alert severity="error" sx={{ mb: 3, overflowWrap: "anywhere" }} onClose={onClose}>
        <AlertTitle>There is no profile “{copy.name}”</AlertTitle>
        {copy.error}
      </Alert>
    );
  }
  return (
    <Alert severity="success" sx={{ mb: 3, overflowWrap: "anywhere" }} onClose={onClose}>
      <AlertTitle>“{copy.name}” is ready</AlertTitle>
      {copy.left_out > 0 &&
        ` ${copy.left_out === 1 ? "1 file" : `${copy.left_out} files`} could not be copied. ${copy.games_left_out ? "A folder could not be read, so games may be missing." : "That is normal for files that programs use only while they run."}`}
    </Alert>
  );
}

/// What deleting a profile means for its files and its devices.
export function DeleteText({ profile, clients }: { profile: Profile; clients: PairedClient[] }) {
  const back = backToMain(profile, clients);
  const total = profile.sizes ? profile.sizes.home_bytes + profile.sizes.games_bytes : undefined;
  return (
    <Stack sx={{ gap: 1.5 }}>
      <span>
        Its Steam sign-in, settings, saves and the games it installed are deleted{size(total)}. Only saves in Steam Cloud can be used again. This
        cannot be undone.
      </span>
      <span>This PC's own games and saves stay.</span>
      {back.length > 0 && (
        <span>
          <b>{list(back.map((client) => deviceName(client, clients)))}</b> {back.length === 1 ? "has" : "have"} no other profile, so{" "}
          {back.length === 1 ? "it gets" : "they get"} the Main profile, with {comesWithMain(back)}. If {back.length === 1 ? "it" : "they"} should not have
          that, first give {back.length === 1 ? "it" : "them"} another profile.
        </span>
      )}
    </Stack>
  );
}

function ResetDialog({ profile, label, onClose }: { profile: Profile; label: string; onClose: () => void }) {
  const daemon = useDaemon();
  const [games, setGames] = useState(false);
  const { busy, error, run } = useAction(onClose);
  return (
    <ConfirmDialog
      open
      title={`Reset ${label}?`}
      confirm={busy ? "Resetting…" : "Reset"}
      destructive
      busy={busy}
      onConfirm={() =>
        void run(async () => {
          await api.resetProfile(profile.id, games);
          daemon.notify("success", `${label} was reset. Its next start asks for a Steam sign-in.`);
        })
      }
      onClose={onClose}
    >
      <ResetText profile={profile} games={games} onGames={setGames} busy={busy} />
      {error}
    </ConfirmDialog>
  );
}

function CopyDialog({ profile, label, profiles, streaming, onClose }: { profile: Profile; label: string; profiles: Profile[]; streaming: boolean; onClose: () => void }) {
  const [name, setName] = useState(() => copyName(profile.name, profiles));
  const [reset, setReset] = useState(false);
  const { busy, error, run } = useAction(onClose);
  const wrong = nameProblem(name, profiles);
  return (
    <ConfirmDialog
      open
      title={`Copy ${label}?`}
      confirm="Copy"
      // Nobody should fill the disk without knowing.
      busy={busy}
      disabled={wrong !== null || !profile.sizes}
      onConfirm={() => void run(() => api.copyProfile(profile.id, { name: name.trim(), color: freeColor(profiles, profile.color ?? undefined), reset }))}
      onClose={onClose}
    >
      <TextField
        label="Name of the copy"
        value={name}
        fullWidth
        error={wrong !== null}
        helperText={wrong ?? " "}
        disabled={busy}
        onChange={(event) => setName(event.target.value)}
        sx={{ mt: 1, mb: 1 }}
        slotProps={{ inputLabel: { shrink: true }, htmlInput: { maxLength: MAX_NAME, autoComplete: "off" } }}
      />
      <CopyText profile={profile} streaming={streaming} reset={reset} onReset={setReset} busy={busy} />
      {error}
    </ConfirmDialog>
  );
}

function DeleteDialog({ profile, label, clients, onClose }: { profile: Profile; label: string; clients: PairedClient[]; onClose: () => void }) {
  const daemon = useDaemon();
  const { busy, error, run } = useAction(onClose);
  return (
    <ConfirmDialog
      open
      title={`Delete ${label}?`}
      confirm={busy ? "Deleting…" : "Delete profile"}
      destructive
      busy={busy}
      onConfirm={() =>
        void run(async () => {
          // Only what the text above names: with a device it does not show, the server refuses.
          await api.deleteProfile(profile.id, profile.clients.length > 0);
          daemon.notify("success", `${label} was deleted.`);
        })
      }
      onClose={onClose}
    >
      <DeleteText profile={profile} clients={clients} />
      {error}
    </ConfirmDialog>
  );
}

/// Runs what a dialog confirms: `onDone` when it worked, and what went wrong to show otherwise.
function useAction(onDone: () => void): { busy: boolean; error: ReactNode; run: (action: () => Promise<void>) => Promise<void> } {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const run = async (action: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await action();
      onDone();
    } catch (e) {
      setError(errorMessage(e));
      setBusy(false);
    }
  };
  return { busy, run, error: error && <Alert severity="error" sx={{ mt: 2 }}>{error}</Alert> };
}

/// How long the profiles were played: read again when a session ends, and every minute while one
/// runs in a profile. Without an answer the page leaves it out.
function usePlayTimes(profiles: Profile[]): PlayTimesSnapshot | null {
  const daemon = useDaemon();
  const [times, setTimes] = useState<PlayTimesSnapshot | null>(null);
  const known = profiles.map((profile) => `${profile.id} ${profile.created_at_ms}`).join("/");
  const running = profiles.some((profile) => profile.in_session);
  const ended = daemon.lastHistoryEntry?.id;
  useEffect(() => {
    if (!daemon.connected || known === "") return;
    let current = true;
    const load = () =>
      api.playTimes().then(
        (next) => {
          if (current) setTimes(next);
        },
        () => {},
      );
    void load();
    const timer = running ? setInterval(() => void load(), 60_000) : undefined;
    return () => {
      current = false;
      clearInterval(timer);
    };
  }, [daemon.connected, known, running, ended]);
  return times;
}

/// Not on a page without profiles: there Settings, Desktop Mode has it.
function DesktopSection() {
  const { connected } = useDaemon();
  const [off, setOff] = useState(false);
  // Its entry in the list of applications tells: asking for its status would start its helper program.
  useEffect(() => {
    if (!connected) return;
    let current = true;
    api.library().then(
      ({ applications }) => current && setOff(!applications.some((application) => application.mode === "desktop")),
      () => {},
    );
    return () => {
      current = false;
    };
  }, [connected]);
  return <DesktopDevicesCard off={off} />;
}

export function ProfilesPage({ navigate }: { navigate: (to: string) => void }) {
  const daemon = useDaemon();
  const [dialog, setDialog] = useState<{ kind: "new" | "devices" | "icon" | "pin" | "change" | "copy" | "reset" | "delete"; id?: string } | null>(null);
  const profiles = daemon.profiles?.profiles ?? [];
  const copy = daemon.profiles?.copy ?? null;
  const playTimes = usePlayTimes(profiles);
  const unavailable = daemon.profiles?.shared_games_unavailable ?? null;
  const clients = daemon.clients?.clients ?? [];
  const streaming = (daemon.session?.phase ?? "idle") !== "idle";
  const close = () => setDialog(null);
  const endCopy = () => void api.cancelProfileCopy().catch((e) => daemon.notify("error", errorMessage(e)));
  const main = daemon.profiles?.main_profile;
  const giveMain = async (client: PairedClient) => {
    try {
      const [{ id, clients: devices }] = assignments(HOST_PROFILE, clients, new Map([[client.fingerprint, true]]), new Set());
      await api.setProfileClients(id, devices);
    } catch (e) {
      daemon.notify("error", errorMessage(e));
    }
  };
  // A profile deleted elsewhere takes its dialog with it.
  const chosen = profiles.find((profile) => profile.id === dialog?.id);

  // Asking for the profiles makes the server measure sizes that are missing or old; they arrive with
  // the live state. It measures only while nothing streams. The same question makes it try
  // whether this PC can share its games, as soon as a profile wants them, and again after it could not.
  const unmeasured = profiles.filter((profile) => !profile.sizes).map((profile) => profile.id).join("/");
  const sharing = profiles.some((profile) => profile.shared_games !== "none");
  useEffect(() => {
    if (daemon.connected && !streaming) api.profiles().catch(() => {});
  }, [daemon.connected, streaming, unmeasured, sharing]);

  const create = (
    <Button variant="contained" startIcon={<Add />} onClick={() => setDialog({ kind: "new" })}>
      New profile
    </Button>
  );
  return (
    <>
      <PageHeader title="Profiles" subtitle={profiles.length > 0 ? EXPLANATION : undefined} actions={profiles.length > 0 && create} />
      {unavailable && (
        <Alert severity="warning" sx={{ mb: 3 }}>
          <AlertTitle>This PC cannot share its games with profiles</AlertTitle>
          <Hint text={unavailable} />
          <Typography variant="body2" sx={{ mt: 0.5 }}>
            Once that is solved, open this page again. Until then, a profile works only with its shared games set to None: change it, and it can
            install its own.
          </Typography>
        </Alert>
      )}
      {copy && !isRunning(copy) && <CopyResult copy={copy} onClose={endCopy} />}
      {clients.filter(hasNothing).map((client) => (
        <NothingAlert key={client.fingerprint} client={client} clients={clients} onMain={() => void giveMain(client)} />
      ))}
      {profiles.length === 0 ? (
        <Card>
          <CardContent sx={{ p: 3 }}>
            <Typography sx={{ mb: 2, maxWidth: "70ch" }}>{EXPLANATION}</Typography>
            <Typography variant="body2" color="text.secondary" sx={{ mb: 2, maxWidth: "70ch" }}>
              You do not need one: without it, everything runs in this PC's own Steam. Once you make one, the page calls that the Main profile,
              and every device keeps it until you give the device another one.
            </Typography>
            {create}
          </CardContent>
        </Card>
      ) : (
        <Box sx={{ display: "grid", gap: 2, gridTemplateColumns: "repeat(auto-fill, minmax(min(100%, 360px), 1fr))", mb: 3 }}>
          {main && <MainProfileCard main={main} clients={clients} navigate={navigate} onDevices={() => setDialog({ kind: "devices", id: HOST_PROFILE })} onIcon={() => setDialog({ kind: "icon" })} onPin={profiles.length > 0 ? () => setDialog({ kind: "pin", id: HOST_PROFILE }) : undefined} />}
          {profiles.map((profile) => (
            <ProfileCard
              key={profile.id}
              profile={profile}
              profiles={profiles}
              clients={clients}
              copy={copy}
              playTimes={playTimes}
              streaming={streaming}
              navigate={navigate}
              onDevices={() => setDialog({ kind: "devices", id: profile.id })}
              onEdit={() => setDialog({ kind: "change", id: profile.id })}
              onPin={() => setDialog({ kind: "pin", id: profile.id })}
              onCopy={() => setDialog({ kind: "copy", id: profile.id })}
              onStopCopy={endCopy}
              onReset={() => setDialog({ kind: "reset", id: profile.id })}
              onDelete={() => setDialog({ kind: "delete", id: profile.id })}
            />
          ))}
        </Box>
      )}
      {profiles.length > 0 && <DesktopSection />}
      {dialog?.kind === "devices" && (chosen || (dialog.id === HOST_PROFILE && main)) && (
        <DevicesDialog id={dialog.id!} clients={clients} profiles={profiles} onClose={close} />
      )}
      {dialog?.kind === "icon" && main && <MainIconDialog current={main.icon} onClose={close} />}
      {dialog?.kind === "pin" && dialog.id === HOST_PROFILE && main && <PinDialog id={HOST_PROFILE} label={`the ${MAIN_PROFILE}`} hasPin={main.has_pin === true} onClose={close} />}
      {dialog?.kind === "pin" && chosen && <PinDialog id={chosen.id} label={profileLabel(chosen, profiles)} hasPin={chosen.has_pin === true} onClose={close} />}
      {(dialog?.kind === "new" || (dialog?.kind === "change" && chosen)) && (
        <ProfileDialog
          editing={chosen}
          profiles={profiles}
          unavailable={unavailable}
          onDone={(saved) => {
            daemon.notify("success", chosen ? `${saved.name} was changed.` : `${saved.name} is ready. Choose its devices on its card.`);
            close();
          }}
          onClose={close}
        />
      )}
      {dialog?.kind === "copy" && chosen && (
        <CopyDialog profile={chosen} label={profileLabel(chosen, profiles)} profiles={profiles} streaming={streaming} onClose={close} />
      )}
      {dialog?.kind === "reset" && chosen && <ResetDialog profile={chosen} label={profileLabel(chosen, profiles)} onClose={close} />}
      {dialog?.kind === "delete" && chosen && <DeleteDialog profile={chosen} label={profileLabel(chosen, profiles)} clients={clients} onClose={close} />}
    </>
  );
}
