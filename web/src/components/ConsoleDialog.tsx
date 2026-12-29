// The dialog that creates a console or changes one.

import { useDeferredValue, useEffect, useMemo, useState, type ReactNode } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Checkbox from "@mui/material/Checkbox";
import CircularProgress from "@mui/material/CircularProgress";
import Dialog from "@mui/material/Dialog";
import DialogActions from "@mui/material/DialogActions";
import DialogContent from "@mui/material/DialogContent";
import DialogTitle from "@mui/material/DialogTitle";
import FormControlLabel from "@mui/material/FormControlLabel";
import InputAdornment from "@mui/material/InputAdornment";
import Radio from "@mui/material/Radio";
import RadioGroup from "@mui/material/RadioGroup";
import Stack from "@mui/material/Stack";
import TextField from "@mui/material/TextField";
import Typography from "@mui/material/Typography";
import Search from "@mui/icons-material/Search";
import { api, errorMessage } from "../api/client";
import type { Console, ConsoleSettings, ConsoleSizes, SharedGame } from "../api/types";
import { matches } from "../config/sections";
import { consoleLabel, freeColor, MAX_NAME, nameProblem } from "../state/consoles";
import { bytes } from "../util/format";
import { ConfirmDialog } from "./common";
import { ColorPicker } from "./ConsoleParts";
import { IconPicker } from "./IconPicker";

/// Games shown at once; the search finds the others.
export const SHOWN_GAMES = 100;

type Games = "all" | "chosen" | "none";

interface Draft extends Omit<ConsoleSettings, "shared_games" | "empties_itself"> {
  emptiesItself: boolean;
  games: Games;
  /// Kept while another choice is selected, so that trying one out loses nothing.
  chosen: number[];
}

export function draftOf({ name, color, icon, view, shared_games, empties_itself = false }: ConsoleSettings): Draft {
  const listed = typeof shared_games !== "string";
  return { name, color, icon, view, emptiesItself: empties_itself, games: listed ? "chosen" : shared_games, chosen: listed ? shared_games : [] };
}

export function settingsOf({ games, chosen, emptiesItself, ...rest }: Draft): ConsoleSettings {
  return { ...rest, name: rest.name.trim(), shared_games: games === "chosen" ? chosen : games, ...(emptiesItself && { empties_itself: true }) };
}

function sizeOf(sizes: ConsoleSizes): number {
  return sizes.home_bytes + sizes.games_bytes;
}

/// Whether saving the draft makes `editing` lose files that it has, or may have, after its next use.
export function losesFiles(draft: Draft, editing?: Console): boolean {
  return editing !== undefined && draft.emptiesItself && !editing.empties_itself && (editing.sizes === null || sizeOf(editing.sizes) > 0);
}

/// What a new console starts with: its own files, and the PC's games if this PC can share them.
export function newConsole(consoles: Console[], unavailable: string | null): ConsoleSettings {
  return { name: "", color: freeColor(consoles), view: "short", shared_games: unavailable ? "none" : "all" };
}

/// Why the draft cannot be saved, or null.
export function problem(draft: Draft, others: Console[]): string | null {
  const name = nameProblem(draft.name, others);
  if (name) return name;
  if (draft.games === "chosen" && draft.chosen.length === 0) return "Choose at least one game, or None.";
  return null;
}

function Option({ value, label, help, disabled }: { value: string; label: string; help: string; disabled?: boolean }) {
  return (
    <FormControlLabel
      value={value}
      disabled={disabled}
      control={<Radio size="small" />}
      sx={{ alignItems: "flex-start", mr: 0, mb: 0.5 }}
      label={
        <Box sx={{ pt: 0.75 }}>
          <Typography variant="body2">{label}</Typography>
          <Typography variant="caption" color="text.secondary" component="p">
            {help}
          </Typography>
        </Box>
      }
    />
  );
}

function Group({ title, children }: { title: string; children: ReactNode }) {
  return (
    <Box component="section" aria-label={title}>
      <Typography variant="subtitle2" sx={{ mb: 0.5 }}>
        {title}
      </Typography>
      {children}
    </Box>
  );
}

/// The PC's games with a tick for each chosen one. `games` is null while they load.
export function GamePicker({ games, chosen, onChange }: { games: SharedGame[] | null; chosen: number[]; onChange: (chosen: number[]) => void }) {
  const [query, setQuery] = useState("");
  const search = useDeferredValue(query.trim());
  const found = useMemo(() => (games ?? []).filter((game) => matches(search, game.title)), [games, search]);
  if (games === null) return <CircularProgress size={20} aria-label="Loading the games" />;
  const picked = new Set(chosen);
  const known = new Set(games.map((game) => game.app_id));
  const missing = chosen.filter((id) => !known.has(id));
  return (
    <Stack sx={{ gap: 1, pl: { sm: 4 } }}>
      {games.length === 0 ? (
        <Alert severity="info">No installed Steam games were found on this PC.</Alert>
      ) : (
        <>
          <TextField
            placeholder="Search games"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            slotProps={{
              htmlInput: { "aria-label": "Search games" },
              input: {
                startAdornment: (
                  <InputAdornment position="start">
                    <Search fontSize="small" />
                  </InputAdornment>
                ),
              },
            }}
          />
          <Box sx={{ maxHeight: 280, overflowY: "auto", border: 1, borderColor: "divider", borderRadius: "3px", px: 1.5, py: 0.5 }}>
            {found.slice(0, SHOWN_GAMES).map((game) => (
              <FormControlLabel
                key={game.app_id}
                sx={{ display: "flex", mr: 0 }}
                control={
                  <Checkbox
                    size="small"
                    checked={picked.has(game.app_id)}
                    onChange={(event) => onChange(event.target.checked ? [...chosen, game.app_id] : chosen.filter((id) => id !== game.app_id))}
                  />
                }
                label={
                  <Typography variant="body2" sx={{ overflowWrap: "anywhere" }}>
                    {game.title}
                    {game.size_bytes != null && (
                      <Box component="span" sx={{ color: "text.secondary" }}>
                        {" "}
                        · {bytes(game.size_bytes)}
                      </Box>
                    )}
                  </Typography>
                }
              />
            ))}
            {found.length > SHOWN_GAMES && (
              <Typography variant="caption" color="text.secondary" component="p" sx={{ py: 1 }}>
                {found.length - SHOWN_GAMES} more. Search to find them.
              </Typography>
            )}
            {found.length === 0 && (
              <Typography variant="body2" color="text.secondary" sx={{ py: 1 }}>
                No game matches.
              </Typography>
            )}
          </Box>
          <Typography variant="caption" color="text.secondary">
            {chosen.length === 1 ? "1 game" : `${chosen.length} games`} chosen
          </Typography>
        </>
      )}
      {missing.length > 0 && (
        <Stack direction="row" sx={{ alignItems: "center", gap: 1, flexWrap: "wrap" }}>
          <Typography variant="caption" color="text.secondary">
            {missing.length === 1 ? "1 chosen game is" : `${missing.length} chosen games are`} not installed on this PC now.
          </Typography>
          <Button size="small" onClick={() => onChange(chosen.filter((id) => known.has(id)))}>
            Take {missing.length === 1 ? "it" : "them"} off the list
          </Button>
        </Stack>
      )}
    </Stack>
  );
}

/// The fields. `editing` also offers what a new console does not need to ask.
export function ConsoleForm({
  draft,
  onChange,
  games,
  unavailable,
  editing,
}: {
  draft: Draft;
  onChange: (changes: Partial<Draft>) => void;
  games: SharedGame[] | null;
  unavailable: string | null;
  editing?: Console;
}) {
  return (
    <Stack sx={{ gap: 2.5 }}>
      <TextField
        label="Name"
        value={draft.name}
        placeholder="Alex"
        autoFocus
        helperText={editing ? "A new name changes nothing else: the sign-in, saves and games stay." : "Usually the person who plays with it."}
        onChange={(event) => onChange({ name: event.target.value })}
        slotProps={{ inputLabel: { shrink: true }, htmlInput: { maxLength: MAX_NAME, autoComplete: "off" } }}
      />
      <Group title="Color">
        <Box sx={{ pt: 0.5 }}>
          <ColorPicker value={draft.color} onChange={(color) => onChange({ color })} />
        </Box>
      </Group>
      <Group title="Icon">
        <Box sx={{ pt: 0.5 }}>
          <IconPicker name={draft.name} color={draft.color} icon={draft.icon} onChange={(icon) => onChange({ icon })} />
        </Box>
      </Group>
      <Group title="Shared games">
        <Typography variant="body2" color="text.secondary">
          The Steam games installed on this PC, without downloading or storing them again. A game starts only if the person's own Steam
          account has it, or gets it through Steam Families.
        </Typography>
        <RadioGroup value={draft.games} onChange={(_, value) => onChange({ games: value as Games })}>
          <Option value="all" label="All installed games" help="Games you install later are included." />
          <Option value="chosen" label="Only the games I choose" help="Only these show as installed." />
          {draft.games === "chosen" && (
            <Box sx={{ pb: 1 }}>
              <GamePicker games={games} chosen={draft.chosen} onChange={(chosen) => onChange({ chosen })} />
            </Box>
          )}
          <Option value="none" label="None" help="The person installs their own games, which take their own space." />
        </RadioGroup>
        {unavailable && draft.games !== "none" && (
          <Alert severity="warning" sx={{ mt: 1 }}>
            This PC cannot share its games now. Choose None to use the console without them.
          </Alert>
        )}
      </Group>
      <Group title="For visitors">
        <FormControlLabel
          sx={{ mr: 0 }}
          disabled={draft.view === "whole"}
          control={<Checkbox size="small" checked={draft.emptiesItself} onChange={(event) => onChange({ emptiesItself: event.target.checked })} />}
          label={<Typography variant="body2">Empties itself after each use</Typography>}
        />
        <Typography variant="caption" color="text.secondary" component="div" sx={{ pl: 4 }}>
          {draft.view === "whole" && (
            <p style={{ margin: "0 0 6px" }}>
              Not possible while it sees this PC's files too: what a visitor leaves there would stay. First choose <b>Only its own files</b> below.
            </p>
          )}
          <p style={{ margin: 0 }}>
            <b>Deleted</b> when a session in it has ended: the Steam sign-in, all settings, all saves and the games it installed itself. A break or a
            lost connection does not end a session. Saves in Steam Cloud are there again wherever the person signs in.
          </p>
          <p style={{ margin: "6px 0 0" }}>
            <b>Kept:</b> its name, devices and settings. This PC's own games never change, and the shared ones are there for the next visitor.
          </p>
          <p style={{ margin: "6px 0 0" }}>Each start then takes some minutes: Steam downloads about 1 GB of its own files again and asks for a sign-in.</p>
        </Typography>
      </Group>
      {editing && (
        <Group title="Files it sees">
          <RadioGroup value={draft.view} onChange={(_, value) => onChange({ view: value as ConsoleSettings["view"] })}>
            <Option value="short" label="Only its own files" help="And the folders you add in Settings, Consoles. Best for most people." />
            <Option
              value="whole"
              label="This PC's files too"
              disabled={draft.emptiesItself}
              help={
                draft.emptiesItself
                  ? "Not possible while it empties itself after each use: what a visitor leaves there would stay."
                  : "Everything except your home folder, other disks included. For programs that need files from elsewhere on this PC."
              }
            />
          </RadioGroup>
          <Typography variant="caption" color="text.secondary" component="p" sx={{ mt: 1.5, overflowWrap: "anywhere" }}>
            Its own files are in {editing.home}
          </Typography>
        </Group>
      )}
    </Stack>
  );
}

/// What goes when a console that was used starts to empty itself.
export function LosesFilesText({ console }: { console: Console }) {
  const size = console.sizes ? ` (${bytes(sizeOf(console.sizes))})` : "";
  return (
    <Stack sx={{ gap: 1.5 }}>
      <span>
        What is in it now goes, too, when its next session has ended: the Steam sign-in, all settings, all saves and the games it installed itself
        {size}. Only saves in Steam Cloud come back. This cannot be undone.
      </span>
      <span>This PC's own games and saves stay.</span>
    </Stack>
  );
}

/// Creates a console, or changes `editing`.
export function ConsoleDialog({
  editing,
  consoles,
  unavailable,
  onDone,
  onClose,
}: {
  editing?: Console;
  consoles: Console[];
  unavailable: string | null;
  onDone: (console: Console) => void;
  onClose: () => void;
}) {
  const [draft, setDraft] = useState(() => draftOf(editing ?? newConsole(consoles, unavailable)));
  const [games, setGames] = useState<SharedGame[] | null>(null);
  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [asking, setAsking] = useState(false);
  const wrong = problem(draft, consoles.filter((console) => console.id !== editing?.id));

  const choosing = draft.games === "chosen";
  useEffect(() => {
    if (!choosing || games !== null) return;
    let current = true;
    api.sharedGames().then(
      (answer) => current && setGames(answer.games),
      (e) => current && setError(errorMessage(e)),
    );
    return () => {
      current = false;
    };
  }, [choosing, games]);

  const save = async (agreed: boolean) => {
    setTried(true);
    if (wrong) return;
    setAsking(!agreed && losesFiles(draft, editing));
    if (!agreed && losesFiles(draft, editing)) return;
    setBusy(true);
    setError(null);
    try {
      const settings = settingsOf(draft);
      onDone(editing ? await api.changeConsole(editing.id, settings) : await api.createConsole(settings));
    } catch (e) {
      setError(errorMessage(e));
      setBusy(false);
    }
  };

  return (
    <Dialog open onClose={busy ? undefined : onClose} maxWidth="sm" fullWidth>
      <Box
        component="form"
        noValidate
        onSubmit={(event) => {
          event.preventDefault();
          void save(false);
        }}
        sx={{ display: "contents" }}
      >
        <DialogTitle>{editing ? `Change ${consoleLabel(editing, consoles)}` : "New console"}</DialogTitle>
        <DialogContent dividers>
          <ConsoleForm draft={draft} onChange={(changes) => setDraft((current) => ({ ...current, ...changes }))} games={games} unavailable={unavailable} editing={editing} />
        </DialogContent>
        {(error || (tried && wrong)) && (
          <Alert severity="error" sx={{ mx: 3, mt: 2, overflowWrap: "anywhere" }}>
            {error ?? wrong}
          </Alert>
        )}
        {editing?.in_session && (
          <Typography variant="caption" color="text.secondary" sx={{ px: 3, pt: 2 }}>
            Changes to its games and files apply the next time it starts.
          </Typography>
        )}
        <DialogActions sx={{ px: 3, py: 2 }}>
          <Button onClick={onClose} disabled={busy}>
            Cancel
          </Button>
          <Button type="submit" variant="contained" disabled={busy}>
            {editing ? "Save" : "Create console"}
          </Button>
        </DialogActions>
      </Box>
      {editing && (
        <ConfirmDialog
          open={asking}
          title={`Empty ${consoleLabel(editing, consoles)} after each use?`}
          confirm="Save"
          destructive
          onConfirm={() => void save(true)}
          onClose={() => setAsking(false)}
        >
          <LosesFilesText console={editing} />
        </ConfirmDialog>
      )}
    </Dialog>
  );
}
