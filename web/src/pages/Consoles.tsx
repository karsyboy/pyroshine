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
import DeleteOutline from "@mui/icons-material/DeleteOutlineOutlined";
import EditOutlined from "@mui/icons-material/EditOutlined";
import RestartAlt from "@mui/icons-material/RestartAlt";
import { api, errorMessage } from "../api/client";
import type { Console, ConsoleCopy, PairedClient, PlayTimesSnapshot } from "../api/types";
import { ConfirmDialog, Facts, Hint, PageHeader } from "../components/common";
import { ConsoleBadge } from "../components/ConsoleParts";
import { ConsoleDialog } from "../components/ConsoleDialog";
import { consoleLabel, copyName, deviceName, freeColor, list, MAX_NAME, nameProblem, playedTexts, playTime, sizeText, strandedBy } from "../state/consoles";
import { useDaemon } from "../state/daemon";
import { bytes } from "../util/format";

const EXPLANATION =
  "A console is a separate Steam on this PC for one person, with its own sign-in and saves. It can play the games that are installed on this PC, without storing them again.";

function sharedText(console: Console): string {
  const games = console.shared_games;
  if (games === "all") return "All of this PC's installed games";
  if (games === "none") return "None. It installs its own games";
  return games.length === 1 ? "1 chosen game" : `${games.length} chosen games`;
}

/// Whether the copy still runs.
function isRunning(copy: ConsoleCopy | null | undefined): copy is ConsoleCopy {
  return copy?.state === "copying" || copy?.state === "waiting";
}

/// What the session or the settings keep the operator from doing, or null.
function obstacle(console: Console): string | null {
  if (console.in_session) return "It is being played now. End the session on Home to copy, reset or delete it.";
  if (console.applications.length > 0) {
    const several = console.applications.length > 1;
    return `The settings always run ${list(console.applications)} in it. To delete it, first change ${several ? "those entries" : "that entry"} under Applications and restart Pyroshine.`;
  }
  return null;
}

function Devices({ console, navigate }: { console: Console; navigate: (to: string) => void }) {
  if (console.clients.length === 0) {
    return (
      <Stack sx={{ gap: 0.75, alignItems: "flex-start" }}>
        <span>None yet</span>
        <Button size="small" variant="outlined" onClick={() => navigate("clients")}>
          Choose a device
        </Button>
      </Stack>
    );
  }
  return (
    <Stack direction="row" sx={{ gap: 0.75, flexWrap: "wrap" }}>
      {console.clients.map((client) => (
        <Chip
          key={client.fingerprint}
          size="small"
          label={client.current ? deviceName(client) : `${deviceName(client)} (may switch to it)`}
          onClick={() => navigate(`clients?client=${client.fingerprint}`)}
        />
      ))}
    </Stack>
  );
}

/// How far a copy is, with a way to stop it.
export function CopyProgress({ copy, onStop }: { copy: ConsoleCopy; onStop: () => void }) {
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
          : "Starting this console stops the copy. Until it is done, it cannot be reset or deleted."}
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

/// How long a console was played and what, as rows of its card; none while there is nothing to tell.
function played(console: Console, times: PlayTimesSnapshot | null): [string, ReactNode][] {
  const time = times?.consoles.find(({ id }) => id === console.id);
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

export function ConsoleCard({
  console,
  consoles,
  copy,
  playTimes,
  streaming,
  navigate,
  onEdit,
  onCopy,
  onStopCopy,
  onReset,
  onDelete,
}: {
  console: Console;
  consoles: Console[];
  /// The copy of any console that runs, or how the last one ended.
  copy?: ConsoleCopy | null;
  /// Null until they arrive.
  playTimes: PlayTimesSnapshot | null;
  /// Something streams, so no sizes are measured.
  streaming: boolean;
  navigate: (to: string) => void;
  onEdit: () => void;
  onCopy: () => void;
  onStopCopy: () => void;
  onReset: () => void;
  onDelete: () => void;
}) {
  const blocked = obstacle(console);
  const copying = isRunning(copy);
  const copied = copying && copy.source === console.id;
  const label = consoleLabel(console, consoles);
  const sizes = console.sizes ? sizeText(console.sizes) : streaming ? "Measured when nothing streams" : "Measuring…";
  return (
    <Card component="section" aria-label={label}>
      <CardContent sx={{ display: "flex", flexDirection: "column", gap: 2, height: "100%", boxSizing: "border-box" }}>
        <Stack direction="row" sx={{ alignItems: "center", gap: 1.5 }}>
          <ConsoleBadge console={console} />
          <Typography variant="h6" component="h2" sx={{ flex: 1, minWidth: 0, overflowWrap: "anywhere" }}>
            {label}
          </Typography>
          <Chip size="small" color={console.in_session ? "success" : "default"} label={console.in_session ? "On" : "Off"} />
        </Stack>
        <Facts
          dense
          rows={[
            ["Devices", <Devices key="devices" console={console} navigate={navigate} />],
            ...played(console, playTimes),
            ["Shared games", sharedText(console)],
            ["Files", console.view === "short" ? "Sees only its own" : "Sees this PC's too, except your home folder"],
            ["Space", sizes],
            ...(console.empties_itself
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
          <Button size="small" variant="outlined" startIcon={<EditOutlined />} onClick={onEdit}>
            Change
          </Button>
          <Button size="small" startIcon={<ContentCopy />} disabled={console.in_session || copying} onClick={onCopy}>
            Copy
          </Button>
          <Button size="small" startIcon={<RestartAlt />} disabled={console.in_session || copied} onClick={onReset}>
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
export function ResetText({ console, games, onGames, busy }: { console: Console; games: boolean; onGames: (games: boolean) => void; busy?: boolean }) {
  return (
    <Stack sx={{ gap: 1.5 }}>
      <span>
        <b>Deleted:</b> the Steam sign-in, all settings and all saves{size(console.sizes?.home_bytes)}. Only saves in Steam Cloud come back. This
        cannot be undone.
      </span>
      <span>
        <b>Kept:</b> the console, its devices, the play times on its card{games ? "" : ", the games it installed"} and this PC's own games. The person signs in to Steam again.
        {games
          ? ""
          : " Games, Proton versions and runtimes that the console installed or updated itself stay with everything in their folders, a few old games' saves included, and run when the next person starts them. Is the console for somebody else now? Then delete them, too."}
      </span>
      <FormControlLabel
        control={<Checkbox checked={games} disabled={busy} onChange={(event) => onGames(event.target.checked)} />}
        label={`Also delete the games and updates it downloaded${size(console.sizes?.games_bytes)}`}
      />
    </Stack>
  );
}

/// What a copy has and the space it takes. `reset` leaves out what a reset deletes.
export function CopyText({
  console,
  streaming,
  reset,
  onReset,
  busy,
}: {
  console: Console;
  streaming: boolean;
  reset: boolean;
  onReset: (reset: boolean) => void;
  busy?: boolean;
}) {
  const { sizes } = console;
  let space = streaming ? "It is measured when nothing streams." : "Measuring…";
  if (sizes?.copy_bytes === 0) {
    space = "Usually none. Both consoles use the same files on the disk until one of them changes them. The copy stops if the disk runs short of space.";
  } else if (sizes) {
    space = `Up to ${bytes(reset ? Math.min(sizes.games_bytes, sizes.copy_bytes) : sizes.copy_bytes)}.`;
  }
  return (
    <Stack sx={{ gap: 1.5 }}>
      <span>
        {reset
          ? "The copy is a new console with the same settings and the games that this one installed, with everything in their folders, whoever put it there. For somebody you do not know, make a new console instead. No device uses it yet."
          : "The copy is a new console with the same settings, games and saves. No device uses it yet."}
      </span>
      {console.empties_itself && <span>It empties itself after each use, too.</span>}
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
export function CopyResult({ copy, navigate, onClose }: { copy: ConsoleCopy; navigate: (to: string) => void; onClose: () => void }) {
  if (copy.state === "failed") {
    return (
      <Alert severity="error" sx={{ mb: 3, overflowWrap: "anywhere" }} onClose={onClose}>
        <AlertTitle>There is no console “{copy.name}”</AlertTitle>
        {copy.error}
      </Alert>
    );
  }
  return (
    <Alert severity="success" sx={{ mb: 3, overflowWrap: "anywhere" }} onClose={onClose}>
      <AlertTitle>“{copy.name}” is ready</AlertTitle>
      Choose the devices that use it under Clients.
      {copy.left_out > 0 &&
        ` ${copy.left_out === 1 ? "1 file" : `${copy.left_out} files`} could not be copied. ${copy.games_left_out ? "A folder could not be read, so games may be missing." : "That is normal for files that programs use only while they run."}`}
      <Box sx={{ mt: 1 }}>
        <Button size="small" color="inherit" variant="outlined" onClick={() => navigate("clients")}>
          Choose a device
        </Button>
      </Box>
    </Alert>
  );
}

/// What deleting a console means for its files and its devices.
export function DeleteText({ console, clients }: { console: Console; clients: PairedClient[] }) {
  const using = console.clients.filter((client) => client.current);
  const limited = new Set(clients.filter((client) => client.settings.console_only).map((client) => client.fingerprint));
  const back = using.filter((client) => !limited.has(client.fingerprint));
  const stranded = strandedBy(console, clients);
  const total = console.sizes ? console.sizes.home_bytes + console.sizes.games_bytes : undefined;
  return (
    <Stack sx={{ gap: 1.5 }}>
      <span>
        Its Steam sign-in, settings, saves and the games it installed are deleted{size(total)}. Only saves in Steam Cloud can be used again. This
        cannot be undone.
      </span>
      <span>This PC's own games and saves stay.</span>
      {back.length > 0 && (
        <span>
          {list(back.map(deviceName))} {back.length === 1 ? "goes" : "go"} back to this PC's own Steam.
        </span>
      )}
      {stranded.length > 0 && (
        <span>
          {list(stranded.map(deviceName))} may use only {stranded.length === 1 ? "its" : "their"} console, so {stranded.length === 1 ? "it is" : "they are"}{" "}
          offered nothing until you choose another one under Clients.
        </span>
      )}
    </Stack>
  );
}

function ResetDialog({ console, label, onClose }: { console: Console; label: string; onClose: () => void }) {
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
          await api.resetConsole(console.id, games);
          daemon.notify("success", `${label} was reset. Its next start asks for a Steam sign-in.`);
        })
      }
      onClose={onClose}
    >
      <ResetText console={console} games={games} onGames={setGames} busy={busy} />
      {error}
    </ConfirmDialog>
  );
}

function CopyDialog({ console, label, consoles, streaming, onClose }: { console: Console; label: string; consoles: Console[]; streaming: boolean; onClose: () => void }) {
  const [name, setName] = useState(() => copyName(console.name, consoles));
  const [reset, setReset] = useState(false);
  const { busy, error, run } = useAction(onClose);
  const wrong = nameProblem(name, consoles);
  return (
    <ConfirmDialog
      open
      title={`Copy ${label}?`}
      confirm="Copy"
      // Nobody should fill the disk without knowing.
      busy={busy}
      disabled={wrong !== null || !console.sizes}
      onConfirm={() => void run(() => api.copyConsole(console.id, { name: name.trim(), color: freeColor(consoles, console.color ?? undefined), reset }))}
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
      <CopyText console={console} streaming={streaming} reset={reset} onReset={setReset} busy={busy} />
      {error}
    </ConfirmDialog>
  );
}

function DeleteDialog({ console, label, clients, onClose }: { console: Console; label: string; clients: PairedClient[]; onClose: () => void }) {
  const daemon = useDaemon();
  const { busy, error, run } = useAction(onClose);
  return (
    <ConfirmDialog
      open
      title={`Delete ${label}?`}
      confirm={busy ? "Deleting…" : "Delete console"}
      destructive
      busy={busy}
      onConfirm={() =>
        void run(async () => {
          // Only what the text above names: with a device it does not show, the server refuses.
          await api.deleteConsole(console.id, console.clients.length > 0);
          daemon.notify("success", `${label} was deleted.`);
        })
      }
      onClose={onClose}
    >
      <DeleteText console={console} clients={clients} />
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

/// How long the consoles were played: read again when a session ends, and every minute while one
/// runs in a console. Without an answer the page leaves it out.
function usePlayTimes(consoles: Console[]): PlayTimesSnapshot | null {
  const daemon = useDaemon();
  const [times, setTimes] = useState<PlayTimesSnapshot | null>(null);
  const known = consoles.map((console) => `${console.id} ${console.created_at_ms}`).join("/");
  const running = consoles.some((console) => console.in_session);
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

export function ConsolesPage({ navigate }: { navigate: (to: string) => void }) {
  const daemon = useDaemon();
  const [dialog, setDialog] = useState<{ kind: "new" | "change" | "copy" | "reset" | "delete"; id?: string } | null>(null);
  const consoles = daemon.consoles?.consoles ?? [];
  const copy = daemon.consoles?.copy ?? null;
  const playTimes = usePlayTimes(consoles);
  const unavailable = daemon.consoles?.shared_games_unavailable ?? null;
  const clients = daemon.clients?.clients ?? [];
  const streaming = (daemon.session?.phase ?? "idle") !== "idle";
  const close = () => setDialog(null);
  const endCopy = () => void api.cancelConsoleCopy().catch((e) => daemon.notify("error", errorMessage(e)));
  // A console deleted elsewhere takes its dialog with it.
  const chosen = consoles.find((console) => console.id === dialog?.id);

  // Asking for the consoles makes the server measure sizes that are missing or old; they arrive with
  // the live state. It measures only while nothing streams. The same question makes it try
  // whether this PC can share its games, as soon as a console wants them, and again after it could not.
  const unmeasured = consoles.filter((console) => !console.sizes).map((console) => console.id).join("/");
  const sharing = consoles.some((console) => console.shared_games !== "none");
  useEffect(() => {
    if (daemon.connected && !streaming) api.consoles().catch(() => {});
  }, [daemon.connected, streaming, unmeasured, sharing]);

  const create = (
    <Button variant="contained" startIcon={<Add />} onClick={() => setDialog({ kind: "new" })}>
      New console
    </Button>
  );
  return (
    <>
      <PageHeader title="Consoles" subtitle={consoles.length > 0 ? EXPLANATION : undefined} actions={consoles.length > 0 && create} />
      {unavailable && (
        <Alert severity="warning" sx={{ mb: 3 }}>
          <AlertTitle>This PC cannot share its games with consoles</AlertTitle>
          <Hint text={unavailable} />
          <Typography variant="body2" sx={{ mt: 0.5 }}>
            Once that is solved, open this page again. Until then, a console works only with its shared games set to None: change it, and it can
            install its own.
          </Typography>
        </Alert>
      )}
      {copy && !isRunning(copy) && <CopyResult copy={copy} navigate={navigate} onClose={endCopy} />}
      {consoles.length === 0 ? (
        <Card>
          <CardContent sx={{ p: 3 }}>
            <Typography sx={{ mb: 2, maxWidth: "70ch" }}>{EXPLANATION}</Typography>
            <Typography variant="body2" color="text.secondary" sx={{ mb: 2, maxWidth: "70ch" }}>
              Without a console everything runs in this PC's own Steam. A new one changes nothing until you choose it for a device.
            </Typography>
            {create}
          </CardContent>
        </Card>
      ) : (
        <Box sx={{ display: "grid", gap: 2, gridTemplateColumns: "repeat(auto-fill, minmax(min(100%, 360px), 1fr))" }}>
          {consoles.map((console) => (
            <ConsoleCard
              key={console.id}
              console={console}
              consoles={consoles}
              copy={copy}
              playTimes={playTimes}
              streaming={streaming}
              navigate={navigate}
              onEdit={() => setDialog({ kind: "change", id: console.id })}
              onCopy={() => setDialog({ kind: "copy", id: console.id })}
              onStopCopy={endCopy}
              onReset={() => setDialog({ kind: "reset", id: console.id })}
              onDelete={() => setDialog({ kind: "delete", id: console.id })}
            />
          ))}
        </Box>
      )}
      {(dialog?.kind === "new" || (dialog?.kind === "change" && chosen)) && (
        <ConsoleDialog
          editing={chosen}
          consoles={consoles}
          unavailable={unavailable}
          onDone={(saved) => {
            daemon.notify("success", chosen ? `${saved.name} was changed.` : `${saved.name} is ready. Choose the devices that use it under Clients.`);
            close();
          }}
          onClose={close}
        />
      )}
      {dialog?.kind === "copy" && chosen && (
        <CopyDialog console={chosen} label={consoleLabel(chosen, consoles)} consoles={consoles} streaming={streaming} onClose={close} />
      )}
      {dialog?.kind === "reset" && chosen && <ResetDialog console={chosen} label={consoleLabel(chosen, consoles)} onClose={close} />}
      {dialog?.kind === "delete" && chosen && <DeleteDialog console={chosen} label={consoleLabel(chosen, consoles)} clients={clients} onClose={close} />}
    </>
  );
}
