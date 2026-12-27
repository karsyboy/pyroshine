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
import Stack from "@mui/material/Stack";
import Typography from "@mui/material/Typography";
import Add from "@mui/icons-material/Add";
import DeleteOutline from "@mui/icons-material/DeleteOutlineOutlined";
import EditOutlined from "@mui/icons-material/EditOutlined";
import RestartAlt from "@mui/icons-material/RestartAlt";
import { api, errorMessage } from "../api/client";
import type { Console, PairedClient, PlayTimesSnapshot } from "../api/types";
import { ConfirmDialog, Facts, Hint, PageHeader } from "../components/common";
import { ConsoleBadge } from "../components/ConsoleParts";
import { ConsoleDialog } from "../components/ConsoleDialog";
import { consoleLabel, deviceName, list, playedTexts, playTime, sizeText, strandedBy } from "../state/consoles";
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

/// What the session or the settings keep the operator from doing, or null.
function obstacle(console: Console): string | null {
  if (console.in_session) return "It is being played now. End the session on Home to reset or delete it.";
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
  playTimes,
  streaming,
  navigate,
  onEdit,
  onReset,
  onDelete,
}: {
  console: Console;
  consoles: Console[];
  /// Null until they arrive.
  playTimes: PlayTimesSnapshot | null;
  /// Something streams, so no sizes are measured.
  streaming: boolean;
  navigate: (to: string) => void;
  onEdit: () => void;
  onReset: () => void;
  onDelete: () => void;
}) {
  const blocked = obstacle(console);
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
          ]}
        />
        {blocked && (
          <Typography variant="body2" color="text.secondary">
            {blocked}
          </Typography>
        )}
        <Stack direction="row" sx={{ gap: 1, flexWrap: "wrap", mt: "auto" }}>
          <Button size="small" variant="outlined" startIcon={<EditOutlined />} onClick={onEdit}>
            Change
          </Button>
          <Button size="small" startIcon={<RestartAlt />} disabled={console.in_session} onClick={onReset}>
            Reset
          </Button>
          <Button size="small" color="error" startIcon={<DeleteOutline />} disabled={blocked !== null} onClick={onDelete}>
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
        {games ? "" : " A few old games keep saves among their own files: in games that the console installed or updated itself, those stay, too."}
      </span>
      <FormControlLabel
        control={<Checkbox checked={games} disabled={busy} onChange={(event) => onGames(event.target.checked)} />}
        label={`Also delete the games and updates it downloaded${size(console.sizes?.games_bytes)}`}
      />
    </Stack>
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
  const [dialog, setDialog] = useState<{ kind: "new" | "change" | "reset" | "delete"; id?: string } | null>(null);
  const consoles = daemon.consoles?.consoles ?? [];
  const playTimes = usePlayTimes(consoles);
  const unavailable = daemon.consoles?.shared_games_unavailable ?? null;
  const clients = daemon.clients?.clients ?? [];
  const streaming = (daemon.session?.phase ?? "idle") !== "idle";
  const close = () => setDialog(null);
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
              playTimes={playTimes}
              streaming={streaming}
              navigate={navigate}
              onEdit={() => setDialog({ kind: "change", id: console.id })}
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
      {dialog?.kind === "reset" && chosen && <ResetDialog console={chosen} label={consoleLabel(chosen, consoles)} onClose={close} />}
      {dialog?.kind === "delete" && chosen && <DeleteDialog console={chosen} label={consoleLabel(chosen, consoles)} clients={clients} onClose={close} />}
    </>
  );
}
